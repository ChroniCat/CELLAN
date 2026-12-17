use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::ai_sandbox::{ALLOWED_OUTPUT_EXTS, virtual_path_for_mount};

use super::AiState;

/// Result of scanning a user prompt for locally existing Windows/UNC paths on the host side.
///
/// Matched paths are automatically attached to the session's sandbox mounts (or custom output dir
/// when preceded by an explicit export cue) and replaced with clean virtual paths in `wire_prompt`
/// so raw host paths never leave the machine.
#[derive(Debug, Clone, Default)]
pub(crate) struct PastedPathIngest {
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

fn looks_like_unc_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 5
        && b[0] == b'\\'
        && b[1] == b'\\'
        && !b[2].is_ascii_whitespace()
        && b[2] != b'\\'
        && b[2] != b'/'
}

fn looks_like_host_path(s: &str) -> bool {
    if looks_like_drive_prefix(s) {
        return true;
    }
    if let Some(rest) = s.strip_prefix(r"\\") {
        let mut parts = rest.split('\\');
        let Some(server) = parts.next() else {
            return false;
        };
        let Some(share) = parts.next() else {
            return false;
        };
        return !server.is_empty()
            && !share.is_empty()
            && !server.contains(|c: char| c.is_whitespace() || c == '/')
            && !share.contains(|c: char| c == '/');
    }
    false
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

fn unc_share_root(raw: &str) -> Option<String> {
    if !looks_like_unc_prefix(raw) {
        return None;
    }
    let after = &raw[2..];
    let mut parts = after.split(['\\', '/']).filter(|s| !s.is_empty());
    let server = parts.next()?;
    let share = parts.next()?;
    Some(format!(
        "\\\\{}\\{}",
        server.to_ascii_lowercase(),
        share.to_ascii_lowercase()
    ))
}

fn is_unc_root_itself(cleaned: &str, root: &str) -> bool {
    let trimmed = cleaned.trim_end_matches(['\\', '/']);
    let mut norm = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        norm.push(if ch == '/' { '\\' } else { ch.to_ascii_lowercase() });
    }
    norm == root
}

fn classify_candidate(
    raw: &str,
    export_cue: bool,
    dead_unc_roots: &mut HashSet<String>,
) -> Option<ResolvedCandidate> {
    let cleaned = strip_non_root_trailing_seps(raw);
    if !looks_like_host_path(cleaned) || contains_illegal_windows_path_chars(cleaned) {
        return None;
    }
    let unc_root = unc_share_root(cleaned);
    if let Some(ref root) = unc_root
        && dead_unc_roots.contains(root)
    {
        return None;
    }

    let path = PathBuf::from(cleaned);
    let path_meta = std::fs::metadata(&path);
    if path_meta.is_err()
        && let Some(root) = unc_root
    {
        if is_unc_root_itself(cleaned, &root) || std::fs::metadata(&root).is_err() {
            dead_unc_roots.insert(root);
            return None;
        }
    }

    if export_cue {
        if let Ok(ref meta) = path_meta
            && meta.is_dir()
        {
            return Some(ResolvedCandidate::OutputDir(path));
        }
        let parent_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.is_dir()));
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
    if path_meta.is_ok() {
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
        if looks_like_drive_prefix(tail) || looks_like_unc_prefix(tail) {
            return abs;
        }
    }
    rest.len()
}

fn resolve_unquoted_span(
    rest: &str,
    export_cue: bool,
    dead_unc_roots: &mut HashSet<String>,
) -> Option<(usize, ResolvedCandidate)> {
    let prefix_len = if looks_like_drive_prefix(rest) {
        3
    } else if looks_like_unc_prefix(rest) {
        2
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
    if let Some(res) = classify_candidate(&full[..end0], export_cue, dead_unc_roots) {
        return Some((end0, res));
    }
    if let Some(root) = unc_share_root(&full[..end0])
        && dead_unc_roots.contains(&root)
    {
        return None;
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
            && let Some(res) = classify_candidate(&full[..cand_end], export_cue, dead_unc_roots)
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
                && let Some(res) =
                    classify_candidate(&full[..cand_end], export_cue, dead_unc_roots)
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

/// Scans `prompt` for pasted local Windows/UNC paths (quoted or unquoted), automatically attaches
/// existing files/folders as read-only sandbox inputs (or updates the session output dir when an
/// explicit export cue precedes the path), and returns the sanitized `wire_prompt` with raw host
/// paths replaced by virtual paths (`/input`, `/files/<name>`, `/output`).
pub(crate) fn ingest_pasted_paths_in_prompt(
    ai: &mut AiState,
    doc_uid: u64,
    prompt: &str,
) -> PastedPathIngest {
    let mut out = String::with_capacity(prompt.len());
    let mut attached_inputs: Vec<(PathBuf, String)> = Vec::new();
    let mut custom_output_dir: Option<PathBuf> = None;
    let mut dead_unc_roots: HashSet<String> = HashSet::new();
    let mut added_mounts = false;

    let mut pos = 0usize;
    while pos < prompt.len() {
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
                if let Some(resolved) = classify_candidate(inner, export_cue, &mut dead_unc_roots) {
                    matched = Some((open_len + rel_close + close_ch.len_utf8(), resolved));
                }
            }
        }

        // Case B: Unquoted Windows drive or UNC path.
        if matched.is_none()
            && can_start_unquoted_path(prompt, pos)
            && (looks_like_drive_prefix(rest) || looks_like_unc_prefix(rest))
        {
            let export_cue = is_preceded_by_export_cue(&prompt[..pos]);
            matched = resolve_unquoted_span(rest, export_cue, &mut dead_unc_roots);
        }

        if let Some((span_len, resolved)) = matched {
            let replacement = match resolved {
                ResolvedCandidate::ReadOnlyInput(path) => {
                    let idx = ai.add_sandbox_mount_no_scan(doc_uid, path.clone());
                    added_mounts = true;
                    let vpath = virtual_path_for_mount(&ai.sandbox_mounts, idx)
                        .unwrap_or_else(|| "/input".to_owned());
                    if !attached_inputs.iter().any(|(_, vp)| vp == &vpath) {
                        attached_inputs.push((path, vpath.clone()));
                    }
                    vpath
                }
                ResolvedCandidate::OutputDir(dir) => {
                    ai.set_sandbox_output_dir(doc_uid, Some(dir.clone()));
                    custom_output_dir = Some(dir);
                    "/output".to_owned()
                }
                ResolvedCandidate::OutputFile { dir, file_name } => {
                    ai.set_sandbox_output_dir(doc_uid, Some(dir.clone()));
                    custom_output_dir = Some(dir);
                    format!("/output/{file_name}")
                }
            };
            out.push_str(&replacement);
            pos += span_len;
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            pos += ch.len_utf8();
        }
    }
    if added_mounts {
        ai.refresh_mount_hint_stats();
    }

    PastedPathIngest {
        wire_prompt: out,
        attached_inputs,
        custom_output_dir,
    }
}
