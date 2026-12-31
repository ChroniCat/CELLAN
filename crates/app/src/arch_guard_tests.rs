//! 统一代码级架构守卫与存量裸写棘轮门禁（Architecture Guardrails & Ratchet Baselines）。
//!
//! 本模块收拢全仓静态架构守卫，全部共享同一套 Rust 词法分析 + 注释/字符串/原始字符串
//! 隔离 + `#[cfg(test)]` / `#[test]` 剔除引擎，确保：
//! - 跨行链式调用与跨行参数（如 `self.wb\n .sheet_mut(...)`、`sh.get_mut(\n r,\n c,\n)`）不漏检；
//! - 行注释、嵌套块注释、普通字符串、原始字符串（`r#"..."#`）与字符字面量不误报；
//! - `#[cfg(test)]` 模块/函数/语句/结构体字段及独立 `#[test]` 函数被准确剔除，且紧邻其后的
//!   生产代码（含同文件后续函数与 `#[cfg(not(test))]` 分支）绝不漏检。
//!
//! ## 门禁覆盖范围
//! 1. **UI / 旧透视表护栏**（0 容忍）：
//!    - 按组件统一检查按钮、选择器、滑块、进度条、弹层、输入框及普通 Enter 提交，业务模块必须复用 ui_kit；
//!    - 右侧侧边栏统一走 ui_kit::side_panel_card，覆盖 SidePanel::right 和 SidePanel::new；
//!    - 所有 egui::ScrollArea 必须在自身的构造链显式设置 .auto_shrink(...)；
//!    - 面向用户的 UI 展示模块禁止对单元格值裸调 Value::display()；
//!    - 已退场的旧 1 代 / 2 代透视表模块、字段与弹窗入口不得回流。
//! 2. **核心与 App 层写入/事务收敛门禁**（全局 0 容忍 + 按文件粒度棘轮基线）：
//!    - `Sheet::get_mut(r, c)` 双参数生产调用（扫描 `crates/core/src` 与 `crates/app/src`）；
//!    - `crates/app/src` 中 `tx_exec.rs` 外禁止 `.undo.push_{structure,chart_edit,pivot_edit,meta}(`
//!      以及全局禁止 `wb.names.{push,remove}(`（0 容忍，由 `tx_exec::tests` 同源委托校验）；
//!    - `crates/app/src` 中 `tx_exec.rs` 外的裸 `.undo.push*(` 按文件设棘轮上限；
//!    - `crates/app/src` 中 `tx_exec.rs` 外的裸 `wb.dirty = true` 按文件设棘轮上限；
//!    - `crates/app/src` 中的 `wb.sheet_mut(` 按文件设棘轮上限，并明确豁免临时工作簿、后台快照与测试夹具。
//! 3. **M2 文档会话与 `SheetApp` 生命周期收敛门禁**（全局 0 容忍 + 顶层字段与 `impl SheetApp` 文件棘轮）：
//!    - 已退场的 `ParkedDoc` 符号全仓生产代码 0 容忍回流（统一走 `doc_session::{DocSession, DocCore, DocState}`）；
//!    - `SheetApp` 顶层字段上限锁定 `<= 28`，冻结 9 个 `DocCore` 投影字段 1:1 对齐且禁止新增散装顶层字段；
//!    - 锁定既有 85 个存量 `impl SheetApp` 文件，并禁止任何新文件及 `doc_session.rs`/`app_state.rs` 生产代码引用 `SheetApp`。
//! 4. **M5.1 G4 协作广播派生值误用守卫**（全局 0 容忍棘轮）：
//!    - 协作广播路径（`local_set(` / `local_set_shared(` 调用处及其所在作用域/绑定来源）禁止使用裸 `.get(r, c)` /
//!      `.get_view(r, c)` / `Sheet::get(...)` 等绕过 `authored_input(` / `input_state(` 读取单元格，防止派生溢出缓存泄漏上线。
//!
//! ## 棘轮收紧机制（Ratchet）
//! - 存量**只减不增**：未登记的新文件默认上限为 `0`，任意文件超上限立即失败并打印全部
//!   `file:line`、当前数量与基线上限。
//! - 当某文件实际计数已低于基线上限时，默认打印 `[arch-ratchet]` 收紧提示（避免阻断并行分支清理），
//!   设置环境变量 `CELLAN_ARCH_STRICT_RATCHET=1` 可启用严格模式强制收紧过松上限。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

// ============================================================================
// 1. Unified Rust Lexer & Production Token Engine
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delim {
    Paren,
    Bracket,
    Brace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind<'a> {
    Ident(&'a str),
    StringLit,
    CharLit,
    NumberLit,
    Lifetime,
    Open(Delim),
    Close(Delim),
    Dot,
    ColonColon,
    Comma,
    Semi,
    Colon,
    Hash,
    Bang,
    Eq,
    EqEq,
    Ne,
    Le,
    Ge,
    FatArrow,
    ThinArrow,
    OtherPunct(char),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Token<'a> {
    pub(crate) kind: TokenKind<'a>,
    /// 1-based line number in the original source file.
    pub(crate) line: usize,
}

pub(crate) struct ParsedSource<'a> {
    pub(crate) lines: Vec<&'a str>,
    pub(crate) tokens: Vec<Token<'a>>,
    allow_comments: HashMap<usize, Vec<&'a str>>,
}

impl<'a> ParsedSource<'a> {
    pub(crate) fn snippet(&self, line: usize) -> &'a str {
        line.checked_sub(1)
            .and_then(|idx| self.lines.get(idx))
            .map(|l| l.trim())
            .unwrap_or("")
    }

    pub(crate) fn has_allow_tag(&self, line: usize, tag: &str) -> bool {
        let needle = format!("arch-allow: {tag}");
        self.allow_comments
            .get(&line)
            .is_some_and(|comments| comments.iter().any(|c| c.contains(&needle)))
    }

    pub(crate) fn has_allow_tag_in_span(&self, start_line: usize, end_line: usize, tag: &str) -> bool {
        let lo = start_line.min(end_line);
        let hi = start_line.max(end_line);
        (lo..=hi).any(|line| self.has_allow_tag(line, tag))
    }
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn record_allow_comment<'a>(
    allow_comments: &mut HashMap<usize, Vec<&'a str>>,
    start_line: usize,
    end_line: usize,
    comment: &'a str,
) {
    if !comment.contains("arch-allow:") {
        return;
    }
    for line in start_line..=end_line {
        allow_comments.entry(line).or_default().push(comment);
    }
}

fn try_scan_raw_string(bytes: &[u8], i: usize, prefix_len: usize, line: &mut usize) -> Option<usize> {
    let mut j = i + prefix_len;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b'\n' {
            *line += 1;
            j += 1;
            continue;
        }
        if bytes[j] == b'"' {
            let mut k = 0usize;
            while k < hashes && bytes.get(j + 1 + k) == Some(&b'#') {
                k += 1;
            }
            if k == hashes {
                return Some(j + 1 + hashes);
            }
        }
        j += 1;
    }
    Some(bytes.len())
}

fn scan_quoted_string(src: &str, bytes: &[u8], quote_pos: usize, line: &mut usize) -> usize {
    let mut j = quote_pos + 1;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'\\' {
            j += 1;
            if j < bytes.len() {
                if bytes[j] == b'\n' {
                    *line += 1;
                    j += 1;
                } else {
                    let ch = src[j..].chars().next().unwrap();
                    j += ch.len_utf8();
                }
            }
            continue;
        }
        if b == b'\n' {
            *line += 1;
            j += 1;
            continue;
        }
        if b == b'"' {
            return j + 1;
        }
        j += 1;
    }
    bytes.len()
}

fn scan_escaped_char_literal(src: &str, bytes: &[u8], quote_pos: usize) -> usize {
    // Assumes bytes[quote_pos] == b'\'' and bytes[quote_pos + 1] == b'\\'
    let mut j = quote_pos + 2;
    if j < bytes.len() {
        let ch = src[j..].chars().next().unwrap();
        j += ch.len_utf8();
    }
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'\'' {
            return j + 1;
        }
        if b == b'\n' || b == b'\r' {
            return j;
        }
        j += 1;
    }
    bytes.len()
}

fn tokenize_rust<'a>(src: &'a str) -> (Vec<Token<'a>>, HashMap<usize, Vec<&'a str>>) {
    let bytes = src.as_bytes();
    let mut tokens = Vec::with_capacity(src.len() / 6);
    let mut allow_comments: HashMap<usize, Vec<&'a str>> = HashMap::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\n' => {
                line += 1;
                i += 1;
                continue;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                let start = i;
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                record_allow_comment(&mut allow_comments, line, line, &src[start..i]);
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let start = i;
                let start_line = line;
                i += 2;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                record_allow_comment(&mut allow_comments, start_line, line, &src[start..i]);
                continue;
            }
            b'"' => {
                let start_line = line;
                i = scan_quoted_string(src, bytes, i, &mut line);
                tokens.push(Token {
                    kind: TokenKind::StringLit,
                    line: start_line,
                });
                continue;
            }
            b'\'' => {
                let start_line = line;
                if bytes.get(i + 1) == Some(&b'\\') {
                    i = scan_escaped_char_literal(src, bytes, i);
                    tokens.push(Token {
                        kind: TokenKind::CharLit,
                        line: start_line,
                    });
                    continue;
                }
                if i + 1 < bytes.len() {
                    let ch = src[i + 1..].chars().next().unwrap();
                    let after = i + 1 + ch.len_utf8();
                    if ch != '\n' && ch != '\r' && ch != '\'' && bytes.get(after) == Some(&b'\'') {
                        i = after + 1;
                        tokens.push(Token {
                            kind: TokenKind::CharLit,
                            line: start_line,
                        });
                        continue;
                    }
                }
                // Lifetime token ('a, 'static, '_)
                i += 1;
                while i < bytes.len() {
                    let ch = src[i..].chars().next().unwrap();
                    if is_ident_continue(ch) {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                tokens.push(Token {
                    kind: TokenKind::Lifetime,
                    line: start_line,
                });
                continue;
            }
            b'0'..=b'9' => {
                let start_line = line;
                let prev_is_dot = tokens
                    .last()
                    .is_some_and(|t| matches!(t.kind, TokenKind::Dot));
                i += 1;
                if prev_is_dot {
                    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                        i += 1;
                    }
                } else {
                    while i < bytes.len()
                        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b'.')
                        && bytes.get(i + 1).is_some_and(|c| c.is_ascii_digit())
                    {
                        i += 2;
                        while i < bytes.len()
                            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                        {
                            i += 1;
                        }
                    }
                    if i > 0
                        && matches!(bytes[i - 1], b'e' | b'E')
                        && matches!(bytes.get(i), Some(b'+' | b'-'))
                    {
                        i += 1;
                        while i < bytes.len()
                            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                        {
                            i += 1;
                        }
                    }
                }
                tokens.push(Token {
                    kind: TokenKind::NumberLit,
                    line: start_line,
                });
                continue;
            }
            _ => {}
        }

        // Prefixed string / raw string / byte char literals (r"...", r#"..."#, b"...", br#"..."#, c"...", cr#"..."#, b'...')
        if b == b'r' {
            let start_line = line;
            if let Some(end) = try_scan_raw_string(bytes, i, 1, &mut line) {
                i = end;
                tokens.push(Token {
                    kind: TokenKind::StringLit,
                    line: start_line,
                });
                continue;
            }
            // Raw identifier: r#<ident>
            if bytes.get(i + 1) == Some(&b'#')
                && i + 2 < bytes.len()
                && src[i + 2..].chars().next().is_some_and(is_ident_start)
            {
                let start = i;
                i += 2;
                while i < bytes.len() {
                    let ch = src[i..].chars().next().unwrap();
                    if is_ident_continue(ch) {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                tokens.push(Token {
                    kind: TokenKind::Ident(&src[start..i]),
                    line: start_line,
                });
                continue;
            }
        } else if b == b'b' || b == b'c' {
            let start_line = line;
            if bytes.get(i + 1) == Some(&b'"') {
                i = scan_quoted_string(src, bytes, i + 1, &mut line);
                tokens.push(Token {
                    kind: TokenKind::StringLit,
                    line: start_line,
                });
                continue;
            }
            if bytes.get(i + 1) == Some(&b'r') {
                if let Some(end) = try_scan_raw_string(bytes, i, 2, &mut line) {
                    i = end;
                    tokens.push(Token {
                        kind: TokenKind::StringLit,
                        line: start_line,
                    });
                    continue;
                }
            }
            if b == b'b' && bytes.get(i + 1) == Some(&b'\'') {
                if bytes.get(i + 2) == Some(&b'\\') {
                    i = scan_escaped_char_literal(src, bytes, i + 1);
                } else if i + 2 < bytes.len() {
                    let ch = src[i + 2..].chars().next().unwrap();
                    let after = i + 2 + ch.len_utf8();
                    i = if bytes.get(after) == Some(&b'\'') {
                        after + 1
                    } else {
                        after
                    };
                } else {
                    i += 2;
                }
                tokens.push(Token {
                    kind: TokenKind::CharLit,
                    line: start_line,
                });
                continue;
            }
        }

        // Identifiers (ASCII fast path + Unicode fallback)
        let first_ch = if b.is_ascii() {
            b as char
        } else {
            src[i..].chars().next().unwrap()
        };
        if is_ident_start(first_ch) {
            let start = i;
            let start_line = line;
            i += first_ch.len_utf8();
            while i < bytes.len() {
                let b2 = bytes[i];
                if b2.is_ascii() {
                    if b2.is_ascii_alphanumeric() || b2 == b'_' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    let ch = src[i..].chars().next().unwrap();
                    if is_ident_continue(ch) {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                }
            }
            tokens.push(Token {
                kind: TokenKind::Ident(&src[start..i]),
                line: start_line,
            });
            continue;
        }

        // Punctuation & delimiters
        let next_b = bytes.get(i + 1).copied();
        let (kind, step) = match (b, next_b) {
            (b':', Some(b':')) => (TokenKind::ColonColon, 2),
            (b'=', Some(b'=')) => (TokenKind::EqEq, 2),
            (b'!', Some(b'=')) => (TokenKind::Ne, 2),
            (b'<', Some(b'=')) => (TokenKind::Le, 2),
            (b'>', Some(b'=')) => (TokenKind::Ge, 2),
            (b'=', Some(b'>')) => (TokenKind::FatArrow, 2),
            (b'-', Some(b'>')) => (TokenKind::ThinArrow, 2),
            (b'(', _) => (TokenKind::Open(Delim::Paren), 1),
            (b')', _) => (TokenKind::Close(Delim::Paren), 1),
            (b'[', _) => (TokenKind::Open(Delim::Bracket), 1),
            (b']', _) => (TokenKind::Close(Delim::Bracket), 1),
            (b'{', _) => (TokenKind::Open(Delim::Brace), 1),
            (b'}', _) => (TokenKind::Close(Delim::Brace), 1),
            (b'.', _) => (TokenKind::Dot, 1),
            (b',', _) => (TokenKind::Comma, 1),
            (b';', _) => (TokenKind::Semi, 1),
            (b':', _) => (TokenKind::Colon, 1),
            (b'#', _) => (TokenKind::Hash, 1),
            (b'!', _) => (TokenKind::Bang, 1),
            (b'=', _) => (TokenKind::Eq, 1),
            _ => (TokenKind::OtherPunct(first_ch), first_ch.len_utf8()),
        };
        tokens.push(Token { kind, line });
        i += step;
    }

    (tokens, allow_comments)
}

fn find_matching_close(tokens: &[Token<'_>], open_idx: usize) -> Option<usize> {
    let TokenKind::Open(target) = tokens.get(open_idx)?.kind else {
        return None;
    };
    let mut stack = vec![target];
    let mut i = open_idx + 1;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Open(d) => stack.push(d),
            TokenKind::Close(d) => {
                if stack.last() == Some(&d) {
                    stack.pop();
                    if stack.is_empty() {
                        return Some(i);
                    }
                } else {
                    return None;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_top_level_commas<'a>(tokens: &'a [Token<'a>]) -> Vec<&'a [Token<'a>]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::Open(_) => depth += 1,
            TokenKind::Close(_) => depth = depth.saturating_sub(1),
            TokenKind::Comma if depth == 0 => {
                let seg = &tokens[start..idx];
                if !seg.is_empty() {
                    parts.push(seg);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        let seg = &tokens[start..];
        if !seg.is_empty() {
            parts.push(seg);
        }
    }
    parts
}

fn is_cfg_test_expr(expr: &[Token<'_>]) -> bool {
    if expr.len() == 1 && expr[0].kind == TokenKind::Ident("test") {
        return true;
    }
    if expr.len() >= 3
        && matches!(expr[1].kind, TokenKind::Open(Delim::Paren))
        && matches!(expr.last().map(|t| t.kind), Some(TokenKind::Close(Delim::Paren)))
        && find_matching_close(expr, 1) == Some(expr.len() - 1)
    {
        let inner = &expr[2..expr.len() - 1];
        match expr[0].kind {
            TokenKind::Ident("not") => return false,
            TokenKind::Ident("all") => {
                return split_top_level_commas(inner)
                    .into_iter()
                    .any(is_cfg_test_expr);
            }
            TokenKind::Ident("any") => {
                let subs = split_top_level_commas(inner);
                return !subs.is_empty() && subs.into_iter().all(is_cfg_test_expr);
            }
            _ => return false,
        }
    }
    false
}

fn is_test_attribute_inner(inner: &[Token<'_>]) -> bool {
    if inner.is_empty() {
        return false;
    }
    // `#[test]` or `#[tokio::test]` / `#[core::prelude::v1::test]`
    if inner.len() == 1 && inner[0].kind == TokenKind::Ident("test") {
        return true;
    }
    if inner.last().map(|t| t.kind) == Some(TokenKind::Ident("test"))
        && inner
            .iter()
            .all(|t| matches!(t.kind, TokenKind::Ident(_) | TokenKind::ColonColon))
        && inner.iter().any(|t| t.kind == TokenKind::ColonColon)
    {
        return true;
    }
    // `#[cfg(test)]` / `#[cfg(all(test, ...))]`
    if inner.len() >= 3
        && inner[0].kind == TokenKind::Ident("cfg")
        && inner[1].kind == TokenKind::Open(Delim::Paren)
        && find_matching_close(inner, 1) == Some(inner.len() - 1)
    {
        return is_cfg_test_expr(&inner[2..inner.len() - 1]);
    }
    false
}

fn skip_outer_attributes(tokens: &[Token<'_>], mut i: usize) -> usize {
    while i + 1 < tokens.len()
        && tokens[i].kind == TokenKind::Hash
        && tokens[i + 1].kind == TokenKind::Open(Delim::Bracket)
    {
        if let Some(close) = find_matching_close(tokens, i + 1) {
            i = close + 1;
        } else {
            return tokens.len();
        }
    }
    i
}

fn skip_visibility_and_qualifiers(tokens: &[Token<'_>], mut i: usize) -> (usize, bool) {
    let mut saw_const = false;
    // Optional `pub` / `pub(...)`
    if i < tokens.len() && tokens[i].kind == TokenKind::Ident("pub") {
        i += 1;
        if i < tokens.len() && tokens[i].kind == TokenKind::Open(Delim::Paren) {
            if let Some(close) = find_matching_close(tokens, i) {
                i = close + 1;
            }
        }
    }
    // Optional item qualifiers (`default`, `unsafe`, `async`, `move`, `const`, `extern "..."`)
    loop {
        if i >= tokens.len() {
            break;
        }
        match tokens[i].kind {
            TokenKind::Ident("default" | "unsafe" | "async" | "move") => {
                i += 1;
            }
            TokenKind::Ident("const") => {
                saw_const = true;
                i += 1;
            }
            TokenKind::Ident("extern") => {
                if tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::Ident("crate")) {
                    break;
                }
                i += 1;
                if tokens.get(i).map(|t| t.kind) == Some(TokenKind::StringLit) {
                    i += 1;
                }
            }
            _ => break,
        }
    }
    (i, saw_const)
}

fn skip_until_body_or_semi(tokens: &[Token<'_>], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Open(Delim::Brace) if depth == 0 => {
                return find_matching_close(tokens, i)
                    .map(|c| c + 1)
                    .unwrap_or(tokens.len());
            }
            TokenKind::Semi if depth == 0 => return i + 1,
            TokenKind::Open(_) => depth += 1,
            TokenKind::Close(_) => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    tokens.len()
}

fn skip_until_semi(tokens: &[Token<'_>], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Semi if depth == 0 => return i + 1,
            TokenKind::Open(_) => depth += 1,
            TokenKind::Close(_) => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    tokens.len()
}

fn skip_header_and_brace_body(tokens: &[Token<'_>], mut i: usize, is_for: bool) -> usize {
    let mut depth = 0usize;
    let mut in_let_pattern = false;
    let mut in_for_pattern = is_for;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Ident("let") if depth == 0 => {
                in_let_pattern = true;
            }
            TokenKind::Eq if depth == 0 && in_let_pattern => {
                in_let_pattern = false;
            }
            TokenKind::Ident("in") if depth == 0 && in_for_pattern => {
                in_for_pattern = false;
            }
            TokenKind::Open(Delim::Brace) if depth == 0 => {
                let close = find_matching_close(tokens, i).unwrap_or(tokens.len().saturating_sub(1));
                if in_let_pattern || in_for_pattern {
                    i = close + 1;
                    continue;
                }
                return (close + 1).min(tokens.len());
            }
            TokenKind::Open(_) => depth += 1,
            TokenKind::Close(_) => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    tokens.len()
}

fn skip_if_expr(tokens: &[Token<'_>], start: usize) -> usize {
    let mut i = skip_header_and_brace_body(tokens, start + 1, false);
    while i < tokens.len() && tokens[i].kind == TokenKind::Ident("else") {
        i += 1;
        if i >= tokens.len() {
            break;
        }
        if tokens[i].kind == TokenKind::Ident("if") {
            i = skip_header_and_brace_body(tokens, i + 1, false);
        } else if tokens[i].kind == TokenKind::Open(Delim::Brace) {
            i = find_matching_close(tokens, i)
                .map(|c| c + 1)
                .unwrap_or(tokens.len());
            break;
        } else {
            break;
        }
    }
    i
}

fn has_matching_angle_gt(tokens: &[Token<'_>], lt_idx: usize) -> bool {
    let mut delim_depth = 0usize;
    let mut angle_depth = 1usize;
    let mut i = lt_idx + 1;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Open(_) => delim_depth += 1,
            TokenKind::Close(_) => {
                if delim_depth == 0 {
                    return false;
                }
                delim_depth -= 1;
            }
            TokenKind::Semi if delim_depth == 0 => return false,
            TokenKind::Colon if delim_depth == 0 => return false,
            TokenKind::OtherPunct('<') if delim_depth == 0 => angle_depth += 1,
            TokenKind::OtherPunct('>') if delim_depth == 0 => {
                angle_depth -= 1;
                if angle_depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn skip_attributed_construct(tokens: &[Token<'_>], start: usize) -> usize {
    let start = skip_outer_attributes(tokens, start);
    if start >= tokens.len() {
        return tokens.len();
    }

    let (kw_idx, saw_const) = skip_visibility_and_qualifiers(tokens, start);
    if kw_idx >= tokens.len() {
        return tokens.len();
    }

    match tokens[kw_idx].kind {
        TokenKind::Ident("mod" | "fn" | "trait" | "impl" | "enum" | "struct" | "union") => {
            return skip_until_body_or_semi(tokens, kw_idx + 1);
        }
        TokenKind::Ident("use" | "type" | "static" | "let") => {
            return skip_until_semi(tokens, kw_idx + 1);
        }
        TokenKind::Ident("extern")
            if tokens.get(kw_idx + 1).map(|t| t.kind) == Some(TokenKind::Ident("crate")) =>
        {
            return skip_until_semi(tokens, kw_idx + 2);
        }
        TokenKind::Open(Delim::Brace) => {
            return find_matching_close(tokens, kw_idx)
                .map(|c| c + 1)
                .unwrap_or(tokens.len());
        }
        TokenKind::Ident("if") => return skip_if_expr(tokens, kw_idx),
        TokenKind::Ident("for") => return skip_header_and_brace_body(tokens, kw_idx + 1, true),
        TokenKind::Ident("while" | "loop" | "match") => {
            return skip_header_and_brace_body(tokens, kw_idx + 1, false);
        }
        _ if saw_const => {
            // `const X: T = ...;` (not `const fn`, which was matched above)
            return skip_until_semi(tokens, kw_idx);
        }
        _ => {}
    }

    // Fallback: struct field, struct literal field, enum variant, match arm, macro call, or expr stmt.
    let mut i = start;
    let mut delim_depth = 0usize;
    let mut angle_depth = 0usize;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Bang
                if delim_depth == 0
                    && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::Open(Delim::Brace)) =>
            {
                return find_matching_close(tokens, i + 1)
                    .map(|c| c + 1)
                    .unwrap_or(tokens.len());
            }
            TokenKind::FatArrow if delim_depth == 0 => {
                // Match arm: `Pat => { ... }` or `Pat => expr,`
                let rhs = i + 1;
                if rhs >= tokens.len() {
                    return tokens.len();
                }
                let next = match tokens[rhs].kind {
                    TokenKind::Open(Delim::Brace) => find_matching_close(tokens, rhs)
                        .map(|c| c + 1)
                        .unwrap_or(tokens.len()),
                    TokenKind::Ident("if") => skip_if_expr(tokens, rhs),
                    TokenKind::Ident("for") => skip_header_and_brace_body(tokens, rhs + 1, true),
                    TokenKind::Ident("while" | "loop" | "match") => {
                        skip_header_and_brace_body(tokens, rhs + 1, false)
                    }
                    _ => {
                        let mut k = rhs;
                        let mut d = 0usize;
                        while k < tokens.len() {
                            match tokens[k].kind {
                                TokenKind::Open(_) => d += 1,
                                TokenKind::Close(_) => {
                                    if d == 0 {
                                        break;
                                    }
                                    d -= 1;
                                }
                                TokenKind::Comma if d == 0 => {
                                    k += 1;
                                    break;
                                }
                                _ => {}
                            }
                            k += 1;
                        }
                        return k;
                    }
                };
                if tokens.get(next).map(|t| t.kind) == Some(TokenKind::Comma) {
                    return next + 1;
                }
                return next;
            }
            TokenKind::Semi if delim_depth == 0 => return i + 1,
            TokenKind::Comma if delim_depth == 0 && angle_depth == 0 => return i + 1,
            TokenKind::OtherPunct('<')
                if delim_depth == 0 && has_matching_angle_gt(tokens, i) =>
            {
                angle_depth += 1;
            }
            TokenKind::OtherPunct('>') if delim_depth == 0 && angle_depth > 0 => {
                angle_depth -= 1;
            }
            TokenKind::Open(_) => delim_depth += 1,
            TokenKind::Close(_) => {
                if delim_depth == 0 {
                    // End of enclosing struct / block / argument list without trailing comma.
                    return i;
                }
                delim_depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    tokens.len()
}

fn strip_test_items<'a>(raw_tokens: Vec<Token<'a>>) -> Vec<Token<'a>> {
    let mut out = Vec::with_capacity(raw_tokens.len());
    let mut i = 0usize;
    while i < raw_tokens.len() {
        // Inner crate/module attribute `#![cfg(test)]` marks the entire file as test-only.
        if i + 2 < raw_tokens.len()
            && raw_tokens[i].kind == TokenKind::Hash
            && raw_tokens[i + 1].kind == TokenKind::Bang
            && raw_tokens[i + 2].kind == TokenKind::Open(Delim::Bracket)
        {
            if let Some(close) = find_matching_close(&raw_tokens, i + 2) {
                if is_test_attribute_inner(&raw_tokens[i + 3..close]) {
                    return Vec::new();
                }
                out.extend_from_slice(&raw_tokens[i..=close]);
                i = close + 1;
                continue;
            }
        }

        // Outer attribute `#[...]`
        if i + 1 < raw_tokens.len()
            && raw_tokens[i].kind == TokenKind::Hash
            && raw_tokens[i + 1].kind == TokenKind::Open(Delim::Bracket)
        {
            if let Some(close) = find_matching_close(&raw_tokens, i + 1) {
                if is_test_attribute_inner(&raw_tokens[i + 2..close]) {
                    i = skip_attributed_construct(&raw_tokens, close + 1);
                    continue;
                }
                out.extend_from_slice(&raw_tokens[i..=close]);
                i = close + 1;
                continue;
            }
        }

        out.push(raw_tokens[i]);
        i += 1;
    }
    out
}

/// 统一生产代码解析入口：剥离行/嵌套块注释、隔离字符串/原始字符串/字符字面量，并剔除
/// 所有 `#[cfg(test)]`、`#[cfg(all(test, ...))]`、`#![cfg(test)]` 与 `#[test]` 项。
pub(crate) fn parse_production_source(src: &str) -> ParsedSource<'_> {
    let lines = src.lines().collect();
    let (raw_tokens, allow_comments) = tokenize_rust(src);
    let tokens = strip_test_items(raw_tokens);
    ParsedSource {
        lines,
        tokens,
        allow_comments,
    }
}

// ============================================================================
// 2. Repository Discovery & Exemption Boundaries
// ============================================================================

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/app must live two levels under workspace root")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    collect_rs_tree(dir, out, false);
}

fn collect_rs_tree(dir: &Path, out: &mut Vec<PathBuf>, include_test_dirs: bool) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if include_test_dirs => panic!("{}: {e}", dir.display()),
        Err(_) => return,
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| match e {
            Ok(entry) => Some(entry.path()),
            Err(e) if include_test_dirs => panic!("{}: {e}", dir.display()),
            Err(_) => None,
        })
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(name, "target" | ".git") || (!include_test_dirs && name == "tests") {
                continue;
            }
            collect_rs_tree(&path, out, include_test_dirs);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn rel_posix(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// 仅用于测试/基准夹具的源码文件（由 `#[cfg(test)] mod ...;` 引入或位于 `tests/` 目录）。
fn is_test_only_file(rel: &str) -> bool {
    rel.ends_with("_tests.rs")
        || rel.ends_with("/tests.rs")
        || rel.ends_with("/test_env.rs")
        || rel.ends_with("/perf_wave_bench.rs")
        || rel.contains("/tests/")
        || rel == "crates/app/src/session_lock/election_state_machine.rs"
        || rel == "crates/core/src/store/state_machine.rs"
}

/// 明确豁免的“纯临时工作簿/导出构建器”文件清单：
/// - 这些文件仅操作全新的临时 `Workbook::new_blank()`（如 AI 沙箱新建导出 `.xlsx`），
///   完全不接触在线 `SheetApp` 或活跃工作簿 `self.wb`。
/// - 守卫会自动校验这些文件在生产代码中不包含任何 `SheetApp` 或 `.wb` 引用，防止豁免漂移。
const TEMP_WORKBOOK_ONLY_FILES: &[&str] = &[
    "crates/app/src/ai_sandbox/io_helpers.rs",
];

fn assert_temp_workbook_only_files_stay_isolated(root: &Path) {
    for &rel in TEMP_WORKBOOK_ONLY_FILES {
        let path = root.join(rel);
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("temp-workbook exempt file `{rel}` unreadable: {e}"));
        let parsed = parse_production_source(&content);
        for (idx, tok) in parsed.tokens.iter().enumerate() {
            assert!(
                tok.kind != TokenKind::Ident("SheetApp"),
                "临时工作簿豁免文件 `{rel}:{}` 出现 `SheetApp` 引用，不得继续整文件豁免",
                tok.line
            );
            if tok.kind == TokenKind::Dot
                && parsed
                    .tokens
                    .get(idx + 1)
                    .is_some_and(|t| t.kind == TokenKind::Ident("wb"))
            {
                panic!(
                    "临时工作簿豁免文件 `{rel}:{}` 出现 `.wb` 引用，不得继续整文件豁免",
                    tok.line
                );
            }
        }
    }
}

// ============================================================================
// 3. Unified Pattern Matchers (Token-level, Multiline-Safe)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) line: usize,
    pub(crate) end_line: usize,
    pub(crate) detail: String,
}

fn count_call_args(tokens: &[Token<'_>], open_paren_idx: usize) -> Option<(usize, usize)> {
    let close_idx = find_matching_close(tokens, open_paren_idx)?;
    let inner = &tokens[open_paren_idx + 1..close_idx];
    if inner.is_empty() {
        return Some((0, close_idx));
    }
    let parts = split_top_level_commas(inner);
    Some((parts.len(), close_idx))
}

/// 检出生产代码中的双参数 `Sheet::get_mut(r, c)`（含跨行写法与 UFCS `Sheet::get_mut(...)`）。
///
/// `crates/core/src/store.rs` 内部实现以及 `crates/core/src/model.rs` 中 `self.cells.get_mut(...)`
/// 属于 `Store::get_mut` 内部委托，按架构边界放行。
fn find_two_arg_sheet_get_mut_hits(rel: &str, parsed: &ParsedSource<'_>) -> Vec<Hit> {
    if rel == "crates/core/src/store.rs" {
        return Vec::new();
    }
    let tokens = &parsed.tokens;
    let mut hits = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        // Method call: `.get_mut(arg1, arg2)`
        if i + 2 < tokens.len()
            && tokens[i].kind == TokenKind::Dot
            && tokens[i + 1].kind == TokenKind::Ident("get_mut")
            && tokens[i + 2].kind == TokenKind::Open(Delim::Paren)
        {
            if let Some((arg_count, close_idx)) = count_call_args(tokens, i + 2) {
                if arg_count == 2 {
                    let is_model_store_delegate = rel == "crates/core/src/model.rs"
                        && i > 0
                        && tokens[i - 1].kind == TokenKind::Ident("cells");
                    if !is_model_store_delegate {
                        hits.push(Hit {
                            line: tokens[i + 1].line,
                            end_line: tokens[close_idx].line,
                            detail: ".get_mut(r, c)".to_owned(),
                        });
                    }
                }
            }
        }
        // UFCS call: `Sheet::get_mut(...)`
        if i + 3 < tokens.len()
            && tokens[i].kind == TokenKind::Ident("Sheet")
            && tokens[i + 1].kind == TokenKind::ColonColon
            && tokens[i + 2].kind == TokenKind::Ident("get_mut")
            && tokens[i + 3].kind == TokenKind::Open(Delim::Paren)
        {
            let end_line = find_matching_close(tokens, i + 3)
                .map(|c| tokens[c].line)
                .unwrap_or(tokens[i + 2].line);
            hits.push(Hit {
                line: tokens[i].line,
                end_line,
                detail: "Sheet::get_mut(...)".to_owned(),
            });
        }
        i += 1;
    }
    hits
}

const FORBIDDEN_PHASE5_UNDO_METHODS: &[&str] = &[
    "push_structure",
    "push_chart_edit",
    "push_pivot_edit",
    "push_meta",
];

/// 检出所有 `.undo.push*(` 调用（含跨行 `self\n .undo\n .push_cow_batch(`）。
fn find_raw_undo_push_hits(parsed: &ParsedSource<'_>) -> Vec<(Hit, String)> {
    let tokens = &parsed.tokens;
    let mut hits = Vec::new();
    for i in 0..tokens.len().saturating_sub(4) {
        if tokens[i].kind == TokenKind::Dot
            && tokens[i + 1].kind == TokenKind::Ident("undo")
            && tokens[i + 2].kind == TokenKind::Dot
            && tokens[i + 4].kind == TokenKind::Open(Delim::Paren)
        {
            if let TokenKind::Ident(method) = tokens[i + 3].kind {
                if method == "push" || method.starts_with("push_") {
                    hits.push((
                        Hit {
                            line: tokens[i + 3].line,
                            end_line: tokens[i + 4].line,
                            detail: format!(".undo.{method}("),
                        },
                        method.to_owned(),
                    ));
                }
            }
        }
    }
    hits
}

/// 检出全局严禁的 `wb.names.push(` / `wb.names.remove(`（含跨行写法）。
pub(crate) fn find_forbidden_defined_name_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    let tokens = &parsed.tokens;
    let mut hits = Vec::new();
    for i in 0..tokens.len().saturating_sub(5) {
        if tokens[i].kind == TokenKind::Ident("wb")
            && tokens[i + 1].kind == TokenKind::Dot
            && tokens[i + 2].kind == TokenKind::Ident("names")
            && tokens[i + 3].kind == TokenKind::Dot
            && tokens[i + 5].kind == TokenKind::Open(Delim::Paren)
        {
            if let TokenKind::Ident(method @ ("push" | "remove")) = tokens[i + 4].kind {
                hits.push(Hit {
                    line: tokens[i].line,
                    end_line: tokens[i + 5].line,
                    detail: format!("wb.names.{method}("),
                });
            }
        }
    }
    hits
}

/// 检出裸 `wb.dirty = true` 赋值（含跨行写法；`==` 不误报；独立命名的临时工作簿如 `draft_wb` 不误报；
/// 显式标注 `// arch-allow: temp-workbook` 的临时副本可豁免）。
fn find_raw_wb_dirty_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    let tokens = &parsed.tokens;
    let mut hits = Vec::new();
    for i in 0..tokens.len().saturating_sub(4) {
        if tokens[i].kind == TokenKind::Ident("wb")
            && tokens[i + 1].kind == TokenKind::Dot
            && tokens[i + 2].kind == TokenKind::Ident("dirty")
            && tokens[i + 3].kind == TokenKind::Eq
            && tokens[i + 4].kind == TokenKind::Ident("true")
        {
            let start_line = tokens[i].line;
            let end_line = tokens[i + 4].line;
            if parsed.has_allow_tag_in_span(start_line, end_line, "temp-workbook") {
                continue;
            }
            hits.push(Hit {
                line: start_line,
                end_line,
                detail: "wb.dirty = true".to_owned(),
            });
        }
    }
    hits
}

/// 检出 `wb.sheet_mut(` 调用（含跨行 `self.wb\n .sheet_mut(...)`）。
///
/// 临时工作簿 / 后台快照豁免边界：
/// 1. 使用独立语义名称的临时/快照工作簿（`working_wb`、`preview_wb`、`draft`、`preview`、
///    `snapshot`、`copy`、`cloned`、`book` 等）在词法层不匹配 `Ident("wb")`，天然豁免；
/// 2. 纯临时导出模块列入 `TEMP_WORKBOOK_ONLY_FILES`（并机械校验其不引用 `SheetApp`/`.wb`）；
/// 3. 若某个已审计的临时克隆/后台线程工作簿局部变量恰好命名为 `wb`，可在调用行添加
///    `// arch-allow: temp-workbook` 注释豁免。
fn find_wb_sheet_mut_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    let tokens = &parsed.tokens;
    let mut hits = Vec::new();
    for i in 0..tokens.len().saturating_sub(3) {
        if tokens[i].kind == TokenKind::Ident("wb")
            && tokens[i + 1].kind == TokenKind::Dot
            && tokens[i + 2].kind == TokenKind::Ident("sheet_mut")
            && tokens[i + 3].kind == TokenKind::Open(Delim::Paren)
        {
            let start_line = tokens[i].line;
            let end_line = tokens[i + 3].line;
            if parsed.has_allow_tag_in_span(start_line, end_line, "temp-workbook") {
                continue;
            }
            hits.push(Hit {
                line: start_line,
                end_line,
                detail: "wb.sheet_mut(".to_owned(),
            });
        }
    }
    hits
}

fn find_matching_angle_close(tokens: &[Token<'_>], lt_idx: usize) -> Option<usize> {
    if tokens.get(lt_idx).map(|t| t.kind) != Some(TokenKind::OtherPunct('<')) {
        return None;
    }
    let mut delim_depth = 0usize;
    let mut angle_depth = 1usize;
    let mut i = lt_idx + 1;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Open(Delim::Brace) | TokenKind::Close(Delim::Brace) if delim_depth == 0 => {
                return None;
            }
            TokenKind::Semi if delim_depth == 0 => return None,
            TokenKind::Open(_) => delim_depth += 1,
            TokenKind::Close(_) => {
                if delim_depth == 0 {
                    return None;
                }
                delim_depth -= 1;
            }
            TokenKind::OtherPunct('<') if delim_depth == 0 => angle_depth += 1,
            TokenKind::OtherPunct('>') if delim_depth == 0 => {
                angle_depth -= 1;
                if angle_depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 词法级提取 `struct <struct_name> { ... }` 的顶层生产字段名（自动跳过属性、可见性、
/// 跨行泛型类型与已剔除的 `#[cfg(test)]` 字段）。
fn extract_struct_field_names<'a>(
    parsed: &ParsedSource<'a>,
    struct_name: &str,
) -> Option<Vec<&'a str>> {
    let tokens = &parsed.tokens;
    let mut i = 0usize;
    while i + 1 < tokens.len() {
        if tokens[i].kind == TokenKind::Ident("struct")
            && tokens[i + 1].kind == TokenKind::Ident(struct_name)
        {
            // Advance past optional generics `<...>` and `where ...` to `{`
            let mut j = i + 2;
            let mut delim_depth = 0usize;
            let mut angle_depth = 0usize;
            let mut open_brace = None;
            while j < tokens.len() {
                match tokens[j].kind {
                    TokenKind::Open(Delim::Brace) if delim_depth == 0 && angle_depth == 0 => {
                        open_brace = Some(j);
                        break;
                    }
                    TokenKind::Semi if delim_depth == 0 && angle_depth == 0 => break,
                    TokenKind::Open(Delim::Paren) if delim_depth == 0 && angle_depth == 0 => break,
                    TokenKind::Open(_) => delim_depth += 1,
                    TokenKind::Close(_) => delim_depth = delim_depth.saturating_sub(1),
                    TokenKind::OtherPunct('<')
                        if delim_depth == 0 && find_matching_angle_close(tokens, j).is_some() =>
                    {
                        angle_depth += 1;
                    }
                    TokenKind::OtherPunct('>') if delim_depth == 0 && angle_depth > 0 => {
                        angle_depth -= 1;
                    }
                    _ => {}
                }
                j += 1;
            }
            let Some(open_idx) = open_brace else {
                i += 2;
                continue;
            };
            let close_idx = find_matching_close(tokens, open_idx)?;
            let body = &tokens[open_idx + 1..close_idx];
            let mut fields = Vec::new();
            let mut k = 0usize;
            while k < body.len() {
                k = skip_outer_attributes(body, k);
                if k >= body.len() {
                    break;
                }
                let (after_vis, _) = skip_visibility_and_qualifiers(body, k);
                k = after_vis;
                if k + 1 < body.len() && body[k + 1].kind == TokenKind::Colon {
                    if let TokenKind::Ident(name) = body[k].kind {
                        fields.push(name);
                    }
                    k += 2;
                }
                // Skip field type until top-level comma or end of struct body.
                let mut d = 0usize;
                let mut a = 0usize;
                while k < body.len() {
                    match body[k].kind {
                        TokenKind::Open(_) => d += 1,
                        TokenKind::Close(_) => d = d.saturating_sub(1),
                        TokenKind::OtherPunct('<') if d == 0 && has_matching_angle_gt(body, k) => {
                            a += 1;
                        }
                        TokenKind::OtherPunct('>') if d == 0 && a > 0 => {
                            a -= 1;
                        }
                        TokenKind::Comma if d == 0 && a == 0 => {
                            k += 1;
                            break;
                        }
                        _ => {}
                    }
                    k += 1;
                }
            }
            return Some(fields);
        }
        i += 1;
    }
    None
}

/// 词法级提取 `enum <enum_name>` 内指定结构体变体 `<variant_name> { ... }` 的顶层字段 `(name, is_bool)`
/// 以及简单单标识类型名（自动跳过属性、注释、字符串与已剔除的 `#[cfg(test)]` 字段）。
fn extract_enum_variant_fields<'a>(
    parsed: &ParsedSource<'a>,
    enum_name: &str,
    variant_name: &str,
) -> Option<Vec<(&'a str, Option<&'a str>)>> {
    let tokens = &parsed.tokens;
    let mut i = 0usize;
    while i + 1 < tokens.len() {
        if tokens[i].kind == TokenKind::Ident("enum")
            && tokens[i + 1].kind == TokenKind::Ident(enum_name)
        {
            let mut j = i + 2;
            let mut delim_depth = 0usize;
            let mut angle_depth = 0usize;
            let mut open_brace = None;
            while j < tokens.len() {
                match tokens[j].kind {
                    TokenKind::Open(Delim::Brace) if delim_depth == 0 && angle_depth == 0 => {
                        open_brace = Some(j);
                        break;
                    }
                    TokenKind::Semi if delim_depth == 0 && angle_depth == 0 => break,
                    TokenKind::Open(_) => delim_depth += 1,
                    TokenKind::Close(_) => delim_depth = delim_depth.saturating_sub(1),
                    TokenKind::OtherPunct('<')
                        if delim_depth == 0 && find_matching_angle_close(tokens, j).is_some() =>
                    {
                        angle_depth += 1;
                    }
                    TokenKind::OtherPunct('>') if delim_depth == 0 && angle_depth > 0 => {
                        angle_depth -= 1;
                    }
                    _ => {}
                }
                j += 1;
            }
            let Some(enum_open) = open_brace else {
                i += 2;
                continue;
            };
            let enum_close = find_matching_close(tokens, enum_open)?;
            let enum_body = &tokens[enum_open + 1..enum_close];
            let mut v = 0usize;
            while v < enum_body.len() {
                v = skip_outer_attributes(enum_body, v);
                if v >= enum_body.len() {
                    break;
                }
                if enum_body[v].kind == TokenKind::Ident(variant_name)
                    && enum_body.get(v + 1).map(|t| t.kind) == Some(TokenKind::Open(Delim::Brace))
                {
                    let var_open = v + 1;
                    let var_close = find_matching_close(enum_body, var_open)?;
                    let var_body = &enum_body[var_open + 1..var_close];
                    let mut fields = Vec::new();
                    let mut k = 0usize;
                    while k < var_body.len() {
                        k = skip_outer_attributes(var_body, k);
                        if k >= var_body.len() {
                            break;
                        }
                        if k + 1 < var_body.len() && var_body[k + 1].kind == TokenKind::Colon {
                            let field_name = match var_body[k].kind {
                                TokenKind::Ident(name) => Some(name),
                                _ => None,
                            };
                            k += 2;
                            let type_start = k;
                            let mut d = 0usize;
                            let mut a = 0usize;
                            while k < var_body.len() {
                                match var_body[k].kind {
                                    TokenKind::Open(_) => d += 1,
                                    TokenKind::Close(_) => d = d.saturating_sub(1),
                                    TokenKind::OtherPunct('<')
                                        if d == 0 && has_matching_angle_gt(var_body, k) =>
                                    {
                                        a += 1;
                                    }
                                    TokenKind::OtherPunct('>') if d == 0 && a > 0 => {
                                        a -= 1;
                                    }
                                    TokenKind::Comma if d == 0 && a == 0 => {
                                        break;
                                    }
                                    _ => {}
                                }
                                k += 1;
                            }
                            let type_tokens = &var_body[type_start..k];
                            let simple_ty = if type_tokens.len() == 1 {
                                match type_tokens[0].kind {
                                    TokenKind::Ident(ty) => Some(ty),
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some(name) = field_name {
                                fields.push((name, simple_ty));
                            }
                            if k < var_body.len() && var_body[k].kind == TokenKind::Comma {
                                k += 1;
                            }
                            continue;
                        }
                        k += 1;
                    }
                    return Some(fields);
                }
                // Skip to next top-level variant comma inside enum body.
                let mut d = 0usize;
                while v < enum_body.len() {
                    match enum_body[v].kind {
                        TokenKind::Open(_) => d += 1,
                        TokenKind::Close(_) => d = d.saturating_sub(1),
                        TokenKind::Comma if d == 0 => {
                            v += 1;
                            break;
                        }
                        _ => {}
                    }
                    v += 1;
                }
            }
            return None;
        }
        i += 1;
    }
    None
}

/// 检出所有针对 `SheetApp` 的 `impl` 块（涵盖 `impl SheetApp {`、`impl crate::SheetApp {`、
/// `impl eframe::App for SheetApp {` 及跨行写法；不误报 `impl Trait<SheetApp> for Other`）。
fn find_impl_sheet_app_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    let tokens = &parsed.tokens;
    let mut hits = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].kind == TokenKind::Ident("impl") {
            let mut j = i + 1;
            let mut delim_depth = 0usize;
            let mut angle_depth = 0usize;
            let mut brace_idx = None;
            while j < tokens.len() {
                match tokens[j].kind {
                    TokenKind::Open(Delim::Brace) if delim_depth == 0 && angle_depth == 0 => {
                        brace_idx = Some(j);
                        break;
                    }
                    TokenKind::Semi if delim_depth == 0 && angle_depth == 0 => break,
                    TokenKind::Open(_) => delim_depth += 1,
                    TokenKind::Close(_) => delim_depth = delim_depth.saturating_sub(1),
                    TokenKind::OtherPunct('<')
                        if delim_depth == 0 && find_matching_angle_close(tokens, j).is_some() =>
                    {
                        angle_depth += 1;
                    }
                    TokenKind::OtherPunct('>') if delim_depth == 0 && angle_depth > 0 => {
                        angle_depth -= 1;
                    }
                    _ => {}
                }
                j += 1;
            }
            if let Some(b_idx) = brace_idx {
                let header = &tokens[i + 1..b_idx];
                // Trim optional `where ...` clause at top level
                let mut d = 0usize;
                let mut a = 0usize;
                let mut header_end = header.len();
                let mut for_pos = None;
                for (h_idx, tok) in header.iter().enumerate() {
                    match tok.kind {
                        TokenKind::Open(_) => d += 1,
                        TokenKind::Close(_) => d = d.saturating_sub(1),
                        TokenKind::OtherPunct('<')
                            if d == 0 && find_matching_angle_close(header, h_idx).is_some() =>
                        {
                            a += 1;
                        }
                        TokenKind::OtherPunct('>') if d == 0 && a > 0 => {
                            a -= 1;
                        }
                        TokenKind::Ident("where") if d == 0 && a == 0 => {
                            header_end = h_idx;
                            break;
                        }
                        TokenKind::Ident("for") if d == 0 && a == 0 && for_pos.is_none() => {
                            for_pos = Some(h_idx);
                        }
                        _ => {}
                    }
                }
                let head = &header[..header_end];
                let target = if let Some(fp) = for_pos {
                    &head[fp + 1..]
                } else if head.first().map(|t| t.kind) == Some(TokenKind::OtherPunct('<')) {
                    if let Some(close_gt) = find_matching_angle_close(head, 0) {
                        &head[close_gt + 1..]
                    } else {
                        head
                    }
                } else {
                    head
                };
                if target
                    .iter()
                    .any(|t| t.kind == TokenKind::Ident("SheetApp"))
                {
                    hits.push(Hit {
                        line: tokens[i].line,
                        end_line: tokens[b_idx].line,
                        detail: "impl ... SheetApp".to_owned(),
                    });
                }
            }
        }
        i += 1;
    }
    hits
}

/// 检出生产代码中任意 `SheetApp` 标识符引用。
fn find_sheet_app_ident_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    parsed
        .tokens
        .iter()
        .filter(|t| t.kind == TokenKind::Ident("SheetApp"))
        .map(|t| Hit {
            line: t.line,
            end_line: t.line,
            detail: "SheetApp".to_owned(),
        })
        .collect()
}

/// 检出生产代码中任意已退场的 `ParkedDoc` 标识符。
fn find_parked_doc_ident_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    parsed
        .tokens
        .iter()
        .filter(|t| t.kind == TokenKind::Ident("ParkedDoc"))
        .map(|t| Hit {
            line: t.line,
            end_line: t.line,
            detail: "ParkedDoc".to_owned(),
        })
        .collect()
}

/// 判定从 `idx` 开始的 token 序列是否为裸单元格读取：
/// - 双参数方法调用 `.get(r, c)` / `.get_view(r, c)`（排除 1 参数的 `sheets.get(si)` / `styles.get(id)` / `map.get(&k)`）；
/// - UFCS 形式 `Sheet::get(...)` / `Sheet::get_view(...)`。
/// 若 `include_value_reads` 为 true，则同时检出 `.value(r, c)` / `.value_ref(r, c)`（仅用于跟踪 `local_set` 单元格实参来源）。
fn match_raw_cell_read_at(
    tokens: &[Token<'_>],
    idx: usize,
    include_value_reads: bool,
) -> Option<(usize, usize, &'static str)> {
    if idx + 2 < tokens.len()
        && tokens[idx].kind == TokenKind::Dot
        && tokens[idx + 2].kind == TokenKind::Open(Delim::Paren)
    {
        if let TokenKind::Ident(method) = tokens[idx + 1].kind {
            let matched = match method {
                "get" => Some(".get(r, c)"),
                "get_view" => Some(".get_view(r, c)"),
                "value" if include_value_reads => Some(".value(r, c)"),
                "value_ref" if include_value_reads => Some(".value_ref(r, c)"),
                _ => None,
            };
            if let Some(detail) = matched {
                if let Some((arg_count, close_idx)) = count_call_args(tokens, idx + 2) {
                    if arg_count == 2 {
                        return Some((tokens[idx + 1].line, tokens[close_idx].line, detail));
                    }
                }
            }
        }
    }
    if idx + 3 < tokens.len()
        && tokens[idx].kind == TokenKind::Ident("Sheet")
        && tokens[idx + 1].kind == TokenKind::ColonColon
        && tokens[idx + 3].kind == TokenKind::Open(Delim::Paren)
    {
        if let TokenKind::Ident(method) = tokens[idx + 2].kind {
            let matched = match method {
                "get" => Some("Sheet::get(...)"),
                "get_view" => Some("Sheet::get_view(...)"),
                "value" if include_value_reads => Some("Sheet::value(...)"),
                "value_ref" if include_value_reads => Some("Sheet::value_ref(...)"),
                _ => None,
            };
            if let Some(detail) = matched {
                if let Some((_, close_idx)) = count_call_args(tokens, idx + 3) {
                    return Some((tokens[idx].line, tokens[close_idx].line, detail));
                }
            }
        }
    }
    None
}

/// 从 `local_set(_, _, _, cell_arg)` 第 4 实参中提取可能绑定单元格数据的局部变量名。
fn extract_cell_arg_idents<'a>(arg_tokens: &[Token<'a>]) -> Vec<&'a str> {
    let mut out = Vec::new();
    for (idx, tok) in arg_tokens.iter().enumerate() {
        let TokenKind::Ident(name) = tok.kind else {
            continue;
        };
        if matches!(
            name,
            "blank" | "Cell" | "Value" | "Some" | "None" | "Ok" | "Err" | "Default" | "self"
                | "true" | "false" | "if" | "else" | "match" | "let" | "ref" | "mut"
        ) {
            continue;
        }
        let prev_is_member_or_path = idx > 0
            && matches!(arg_tokens[idx - 1].kind, TokenKind::Dot | TokenKind::ColonColon);
        let next_is_call_or_path = arg_tokens
            .get(idx + 1)
            .is_some_and(|t| matches!(t.kind, TokenKind::Open(Delim::Paren) | TokenKind::ColonColon));
        if !prev_is_member_or_path && !next_is_call_or_path && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// G4 词法检查器：检出协作广播路径（`local_set(` / `local_set_shared(`）附近绕过
/// `authored_input(` / `input_state(` 的裸单元格读取（双参数 `.get(r, c)` / `.get_view(r, c)` /
/// `Sheet::get(...)` 等）。
///
/// 返回 `(扫描到的生产 local_set/local_set_shared 调用数, 违规命中列表)`：
/// 1. 直接扫描第 4 实参表达式内的裸单元格读取（支持跨行链式调用）；
/// 2. 沿当前函数体回溯第 4 实参局部变量的 `let [mut] <var> = ...;` 初始化表达式（允许跨语句/跨嵌套块）；
/// 3. 扫描当前活跃作用域路径（内层块及紧邻父块头部，跳过已闭合的无关兄弟块，限制在 25 行窗口且不跨函数边界），
///    捕获 `if let Some(c) = sh.get(r, c) { peer.local_set(..., &c); }` 与 `match sh.get(r, c)` 等写法。
fn find_collab_broadcast_raw_get_hits(parsed: &ParsedSource<'_>) -> (usize, Vec<Hit>) {
    #[derive(Clone, Copy)]
    struct BraceScope {
        open_idx: usize,
        is_fn: bool,
    }

    let tokens = &parsed.tokens;
    let mut brace_stack: Vec<BraceScope> = Vec::new();
    let mut paren_depth = 0usize;
    let mut pending_fn_depth: Option<usize> = None;
    let mut local_set_sites = 0usize;
    let mut hits: Vec<Hit> = Vec::new();
    let mut seen: HashSet<(usize, &'static str)> = HashSet::new();

    let mut record_hit = |start_line: usize, end_line: usize, detail: &'static str, call_line: usize| {
        if parsed.has_allow_tag_in_span(start_line, end_line, "collab-raw-get")
            || parsed.has_allow_tag(call_line, "collab-raw-get")
        {
            return;
        }
        if seen.insert((start_line, detail)) {
            hits.push(Hit {
                line: start_line,
                end_line,
                detail: format!("{detail} near collab local_set (L{call_line})"),
            });
        }
    };

    for i in 0..tokens.len() {
        match tokens[i].kind {
            TokenKind::Open(Delim::Paren | Delim::Bracket) => {
                paren_depth += 1;
            }
            TokenKind::Close(Delim::Paren | Delim::Bracket) => {
                paren_depth = paren_depth.saturating_sub(1);
            }
            TokenKind::Ident("fn")
                if paren_depth == 0
                    && matches!(tokens.get(i + 1).map(|t| t.kind), Some(TokenKind::Ident(_))) =>
            {
                pending_fn_depth = Some(brace_stack.len());
            }
            TokenKind::Semi if paren_depth == 0 => {
                if pending_fn_depth == Some(brace_stack.len()) {
                    pending_fn_depth = None;
                }
            }
            TokenKind::Open(Delim::Brace) => {
                let is_fn = paren_depth == 0 && pending_fn_depth == Some(brace_stack.len());
                if is_fn {
                    pending_fn_depth = None;
                }
                brace_stack.push(BraceScope { open_idx: i, is_fn });
            }
            TokenKind::Close(Delim::Brace) => {
                brace_stack.pop();
            }
            _ => {}
        }

        // Match `.local_set(sheet, row, col, cell)` or `.local_set_shared(sheet, row, col, cell)`.
        if i + 2 >= tokens.len()
            || tokens[i].kind != TokenKind::Dot
            || !matches!(
                tokens[i + 1].kind,
                TokenKind::Ident("local_set" | "local_set_shared")
            )
            || tokens[i + 2].kind != TokenKind::Open(Delim::Paren)
        {
            continue;
        }
        let Some((arg_count, close_idx)) = count_call_args(tokens, i + 2) else {
            continue;
        };
        if arg_count != 4 {
            continue;
        }
        local_set_sites += 1;
        let call_line = tokens[i + 1].line;
        let args = split_top_level_commas(&tokens[i + 3..close_idx]);
        if args.len() != 4 {
            continue;
        }
        let cell_arg = args[3];

        // 1) Inline check inside the 4th argument expression.
        for k in 0..cell_arg.len() {
            if let Some((s, e, detail)) = match_raw_cell_read_at(cell_arg, k, true) {
                record_hit(s, e, detail, call_line);
            }
        }

        // Determine enclosing function body start (never cross function boundaries).
        let fn_start = brace_stack
            .iter()
            .rev()
            .find(|b| b.is_fn)
            .map(|b| b.open_idx + 1)
            .unwrap_or(0);

        // 2) Trace `let [mut] <var> ... = <init>;` bindings for identifiers referenced in `cell_arg`.
        let arg_idents = extract_cell_arg_idents(cell_arg);
        if !arg_idents.is_empty() {
            let mut k = fn_start;
            while k < i {
                if tokens[k].kind == TokenKind::Ident("let") {
                    let mut name_idx = k + 1;
                    if tokens.get(name_idx).map(|t| t.kind) == Some(TokenKind::Ident("mut")) {
                        name_idx += 1;
                    }
                    if let Some(Token {
                        kind: TokenKind::Ident(bound),
                        ..
                    }) = tokens.get(name_idx)
                    {
                        if arg_idents.contains(bound) {
                            let stmt_end = skip_until_semi(tokens, name_idx + 1).min(i);
                            for m in (name_idx + 1)..stmt_end {
                                if let Some((s, e, detail)) = match_raw_cell_read_at(tokens, m, true)
                                {
                                    record_hit(s, e, detail, call_line);
                                }
                            }
                        }
                    }
                }
                k += 1;
            }
        }

        // 3) Scan active enclosing block(s) preceding `local_set` (skipping already-closed sibling blocks).
        let active_start = if let Some(inner) = brace_stack.last() {
            let parent = if !inner.is_fn && brace_stack.len() >= 2 {
                let p = brace_stack[brace_stack.len() - 2];
                if p.open_idx + 1 >= fn_start
                    && tokens[p.open_idx].line + 25 >= call_line
                {
                    p.open_idx + 1
                } else {
                    inner.open_idx + 1
                }
            } else {
                inner.open_idx + 1
            };
            parent.max(fn_start)
        } else {
            fn_start
        };
        let min_line = call_line.saturating_sub(25);
        let mut k = active_start;
        while k < i {
            if tokens[k].kind == TokenKind::Open(Delim::Brace) {
                if let Some(close) = find_matching_close(tokens, k) {
                    if close < i {
                        // Skip closed sibling block before `local_set`.
                        k = close + 1;
                        continue;
                    }
                }
            }
            if tokens[k].line >= min_line {
                if let Some((s, e, detail)) = match_raw_cell_read_at(tokens, k, false) {
                    record_hit(s, e, detail, call_line);
                }
            }
            k += 1;
        }
    }

    (local_set_sites, hits)
}

// ============================================================================
// 4. Generic Ratchet Baseline Engine
// ============================================================================

#[derive(Clone, Debug)]
struct FileHits {
    rel: String,
    entries: Vec<(usize, String, String)>, // (line, detail, snippet)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RatchetSlack {
    rel: String,
    cap: usize,
    actual: usize,
}

#[derive(Clone, Debug)]
struct RatchetOutcome {
    total_actual: usize,
    total_cap: usize,
    slack: Vec<RatchetSlack>,
}

fn strict_ratchet_enabled() -> bool {
    std::env::var("CELLAN_ARCH_STRICT_RATCHET").as_deref() == Ok("1")
}

fn evaluate_ratchet(
    rule_name: &str,
    baseline: &[(&str, usize)],
    observed: &[FileHits],
    strict_tighten: bool,
) -> Result<RatchetOutcome, String> {
    let mut caps: BTreeMap<&str, usize> = BTreeMap::new();
    let mut config_errors = Vec::new();
    for &(rel, cap) in baseline {
        if cap == 0 {
            config_errors.push(format!(
                "基线表 `{rule_name}` 不应包含上限为 0 的条目 `{rel}`（未列文件默认上限即 0，请直接删除）"
            ));
        }
        if caps.insert(rel, cap).is_some() {
            config_errors.push(format!("基线表 `{rule_name}` 包含重复文件路径 `{rel}`"));
        }
    }
    if !config_errors.is_empty() {
        return Err(config_errors.join("\n"));
    }

    let mut observed_map: BTreeMap<&str, &FileHits> = BTreeMap::new();
    for fh in observed {
        observed_map.insert(fh.rel.as_str(), fh);
    }

    let mut regressions = Vec::new();
    let mut total_actual = 0usize;

    for fh in observed {
        let actual = fh.entries.len();
        if actual == 0 {
            continue;
        }
        total_actual += actual;
        let cap = caps.get(fh.rel.as_str()).copied().unwrap_or(0);
        if actual > cap {
            let mut block = format!(
                "- {} : actual={} > baseline_cap={} (+{})",
                fh.rel,
                actual,
                cap,
                actual - cap
            );
            for (line, detail, snippet) in &fh.entries {
                block.push_str(&format!("\n    {}:{line} [{detail}]: {snippet}", fh.rel));
            }
            regressions.push(block);
        }
    }

    let mut slack = Vec::new();
    let mut total_cap = 0usize;
    for (&rel, &cap) in &caps {
        total_cap += cap;
        let actual = observed_map
            .get(rel)
            .map(|fh| fh.entries.len())
            .unwrap_or(0);
        if actual < cap {
            slack.push(RatchetSlack {
                rel: rel.to_owned(),
                cap,
                actual,
            });
        }
    }

    if !regressions.is_empty() {
        return Err(format!(
            "架构棘轮门禁 `{rule_name}` 超限（存量只减不增，新文件默认上限为 0；total actual={total_actual}, baseline_cap={total_cap}）：\n{}",
            regressions.join("\n")
        ));
    }

    if strict_tighten && !slack.is_empty() {
        let lines: Vec<String> = slack
            .iter()
            .map(|s| {
                format!(
                    "- {} : actual={} < baseline_cap={} (可收紧 -{})",
                    s.rel,
                    s.actual,
                    s.cap,
                    s.cap - s.actual
                )
            })
            .collect();
        return Err(format!(
            "严格棘轮模式（CELLAN_ARCH_STRICT_RATCHET=1）检测到 `{rule_name}` 存在可收紧余量，请下调基线上限（降为 0 则删除该条目）：\n{}",
            lines.join("\n")
        ));
    }

    Ok(RatchetOutcome {
        total_actual,
        total_cap,
        slack,
    })
}

fn enforce_ratchet(rule_name: &str, baseline: &[(&str, usize)], observed: &[FileHits]) {
    let strict = strict_ratchet_enabled();
    match evaluate_ratchet(rule_name, baseline, observed, strict) {
        Ok(outcome) => {
            if !outcome.slack.is_empty() {
                eprintln!(
                    "[arch-ratchet] `{rule_name}` 已低于基线上限（total {} / {}），可及时收紧以下文件上限：",
                    outcome.total_actual, outcome.total_cap
                );
                for s in &outcome.slack {
                    let action = if s.actual == 0 {
                        "建议直接删除基线条目（归零）".to_owned()
                    } else {
                        format!("建议将上限收紧为 {}", s.actual)
                    };
                    eprintln!(
                        "  [tighten] {}: {} -> {} ({action})",
                        s.rel, s.cap, s.actual
                    );
                }
            }
        }
        Err(msg) => panic!("{msg}"),
    }
}

// ============================================================================
// 5. Shared Phase-5 Zero-Tolerance Guardrail (also called by tx_exec::tests)
// ============================================================================

/// 统一校验：`crates/app/src` 中 `tx_exec.rs` 外严禁 `.undo.push_{structure,chart_edit,pivot_edit,meta}(`，
/// 且全 `crates/app/src` 生产代码严禁直接调用 `wb.names.push(` / `wb.names.remove(`。
pub(crate) fn assert_no_bypassed_phase5_undo_or_defined_names() {
    let root = repo_root();
    let app_src = root.join("crates/app/src");
    let mut files = Vec::new();
    collect_rs_files(&app_src, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust sources under {}",
        app_src.display()
    );

    let mut violations = Vec::new();
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let parsed = parse_production_source(&content);

        if rel != "crates/app/src/tx_exec.rs" {
            for (hit, method) in find_raw_undo_push_hits(&parsed) {
                if FORBIDDEN_PHASE5_UNDO_METHODS.contains(&method.as_str()) {
                    violations.push(format!(
                        "{rel}:{} [forbidden `{}` outside tx_exec.rs]: {}",
                        hit.line,
                        hit.detail,
                        parsed.snippet(hit.line)
                    ));
                }
            }
        }
        for hit in find_forbidden_defined_name_hits(&parsed) {
            violations.push(format!(
                "{rel}:{} [direct defined-name mutation `{}`]: {}",
                hit.line,
                hit.detail,
                parsed.snippet(hit.line)
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Phase 5 transaction convergence guardrail violations:\n{}",
        violations.join("\n")
    );
}

// ============================================================================
// 6. Per-File Ratchet Baseline Tables (M1-3 Locked Inventory)
// ============================================================================

/// 生产代码双参数 `Sheet::get_mut(r, c)` 存量基线（M1-2 已彻底清零，全局 0 容忍）。
const SHEET_GET_MUT_2ARG_BASELINE: &[(&str, usize)] = &[];

/// `crates/app/src` 中 `tx_exec.rs` 外裸 `.undo.push*(` 存量基线（M5 收官压降至 12 处；
/// 粘贴/剪切/填充/查找替换/`wps_menus`/`wps_tools` 已全部清零并受防回流守卫锁死）。
///
/// 注：`push_structure`、`push_chart_edit`、`push_pivot_edit`、`push_meta` 在所有非 `tx_exec.rs` 文件中
/// 始终保持全局 0 容忍，不受本表放行。
const RAW_UNDO_PUSH_BASELINE: &[(&str, usize)] = &[
    ("crates/app/src/cell_shift.rs", 2),
    ("crates/app/src/csv_import.rs", 2),
    ("crates/app/src/data_reorder.rs", 2),
    ("crates/app/src/headless_probes.rs", 2),
];

/// `crates/app/src` 中 `tx_exec.rs` 外裸 `wb.dirty = true` 存量基线（M5 收官压降至 122 处；
/// 粘贴/剪切/填充/查找替换家族已全部清零并受防回流守卫锁死）。
const RAW_WB_DIRTY_BASELINE: &[(&str, usize)] = &[
    ("crates/app/src/cell_edit.rs", 1),
    ("crates/app/src/cell_edit_ops.rs", 2),
    ("crates/app/src/chart_ui.rs", 1),
    ("crates/app/src/collaboration/events.rs", 4),
    ("crates/app/src/collaboration/rejoin.rs", 2),
    ("crates/app/src/csv_import.rs", 1),
    ("crates/app/src/data_reorder.rs", 1),
    ("crates/app/src/document_tasks.rs", 1),
    ("crates/app/src/headless_probes.rs", 3),
    ("crates/app/src/pivot_desktop.rs", 1),
    ("crates/app/src/pivot_ui/slicer_ui.rs", 1),
    ("crates/app/src/recovery/panel.rs", 1), // RestoreWorker::load 恢复快照标记 dirty
    ("crates/app/src/small_dialogs/cell_sheet.rs", 2),
    ("crates/app/src/small_dialogs/what_if_formula.rs", 1),
    ("crates/app/src/structural_ops.rs", 2),
    ("crates/app/src/wps_menus.rs", 1),
];

/// `crates/app/src` 中生产 `wb.sheet_mut(` 存量基线（M5 收官压降至 405 处，含 5 处跨行 `self.wb\n .sheet_mut(`；
/// 已自动豁免独立命名的临时/快照工作簿如 `working_wb`/`preview_wb`/`draft`/`snapshot`/`copy` 与纯导出模块
/// `ai_sandbox/io_helpers.rs`）。
const APP_WB_SHEET_MUT_BASELINE: &[(&str, usize)] = &[
    ("crates/app/src/ai_sandbox/host_ops.rs", 2), // 仅计在线 app.wb；working_wb 沙箱工作副本已豁免
    ("crates/app/src/canvas_objects.rs", 12),
    ("crates/app/src/cell_edit.rs", 10), // 仅计在线 self.wb；preview_wb/cloned 预演副本已豁免
    ("crates/app/src/cell_edit_ops.rs", 2),
    ("crates/app/src/cell_images.rs", 2), // 仅计在线 self.wb；draft 协作草稿已豁免
    ("crates/app/src/cell_shift.rs", 2),
    ("crates/app/src/chart_ui.rs", 5),
    ("crates/app/src/clipboard/notes.rs", 5),
    ("crates/app/src/clipboard/office.rs", 4),
    ("crates/app/src/clipboard/paste.rs", 10),
    ("crates/app/src/clipboard/rules.rs", 2),
    ("crates/app/src/clipboard/run_history.rs", 1),
    ("crates/app/src/clipboard/sparse.rs", 18),
    ("crates/app/src/clipboard/special.rs", 4),
    ("crates/app/src/collaboration/events.rs", 10),
    ("crates/app/src/collaboration/rejoin.rs", 2),
    ("crates/app/src/column_clip.rs", 3),
    ("crates/app/src/comments_panel.rs", 2),
    ("crates/app/src/csv_import.rs", 1),
    ("crates/app/src/data_reorder.rs", 2), // 仅计在线 self.wb；draft 协作草稿已豁免
    ("crates/app/src/fill_ops.rs", 11),
    ("crates/app/src/frame_pipeline.rs", 2),
    ("crates/app/src/grid/headers.rs", 1),
    ("crates/app/src/headless_probes.rs", 16),
    ("crates/app/src/layout_drag.rs", 4),
    ("crates/app/src/main.rs", 3), // 仅在线 self.wb；preview/snapshot 已豁免
    ("crates/app/src/pivot_desktop.rs", 1),
    ("crates/app/src/pivot_ui.rs", 1),
    ("crates/app/src/recalc_sched.rs", 1),
    ("crates/app/src/small_dialogs/cell_sheet.rs", 3),
    ("crates/app/src/small_dialogs/review_security.rs", 2),
    ("crates/app/src/small_dialogs/what_if_formula.rs", 2),
    ("crates/app/src/solver.rs", 2), // 含 1 处 verify(mut wb: Workbook) 独立克隆与 1 处 self.wb
    ("crates/app/src/structural_ops.rs", 3),
    ("crates/app/src/validation.rs", 1),
    ("crates/app/src/wps_menus.rs", 20),
    ("crates/app/src/wps_tools.rs", 11),
];

/// 裸输入框已全部迁入 ui_kit。保留原棘轮接口，禁止新增额度。
const BARE_TEXT_EDIT_BASELINE: &[(&str, usize)] = &[];

// ============================================================================
// 7. Existing UI & Legacy Guardrails (Unified onto Token Engine)
// ============================================================================

mod ui_components;

#[test]
fn right_side_panels_must_use_ui_kit_side_panel_card() {
    let violations = &ui_components::audit().panels;
    assert!(
        violations.is_empty(),
        "请通过 ui_kit::side_panel_card 创建右侧栏，防止内容撑宽和回弹：\n{}",
        violations.join("\n")
    );
}

#[test]
fn scroll_areas_must_set_auto_shrink() {
    let audit = ui_components::audit();
    let checked = audit.scroll_count;
    assert!(
        checked >= 40,
        "预期扫描到全仓 40+ 处 ScrollArea，实际仅 {checked}"
    );
    assert!(
        audit.scroll.is_empty(),
        "请在每个 ScrollArea 自身的构造链显式设置 .auto_shrink(...)：\n{}",
        audit.scroll.join("\n")
    );
}

fn find_bare_value_display_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    let tokens = &parsed.tokens;
    let mut hits = Vec::new();
    let mut seen_lines = HashSet::new();

    for i in 0..tokens.len() {
        // Pattern 1: `.value.display()`
        if i + 5 < tokens.len()
            && tokens[i].kind == TokenKind::Dot
            && tokens[i + 1].kind == TokenKind::Ident("value")
            && tokens[i + 2].kind == TokenKind::Dot
            && tokens[i + 3].kind == TokenKind::Ident("display")
            && tokens[i + 4].kind == TokenKind::Open(Delim::Paren)
            && tokens[i + 5].kind == TokenKind::Close(Delim::Paren)
        {
            let start_line = tokens[i + 1].line;
            let end_line = tokens[i + 5].line;
            if !parsed.has_allow_tag_in_span(start_line, end_line, "raw-value-display")
                && seen_lines.insert(start_line)
            {
                hits.push(Hit {
                    line: start_line,
                    end_line,
                    detail: ".value.display()".to_owned(),
                });
            }
            continue;
        }
        // Pattern 2: `.value(...).display()`
        if i + 2 < tokens.len()
            && tokens[i].kind == TokenKind::Dot
            && tokens[i + 1].kind == TokenKind::Ident("value")
            && tokens[i + 2].kind == TokenKind::Open(Delim::Paren)
        {
            if let Some(close) = find_matching_close(tokens, i + 2) {
                if close + 4 < tokens.len()
                    && tokens[close + 1].kind == TokenKind::Dot
                    && tokens[close + 2].kind == TokenKind::Ident("display")
                    && tokens[close + 3].kind == TokenKind::Open(Delim::Paren)
                    && tokens[close + 4].kind == TokenKind::Close(Delim::Paren)
                {
                    let start_line = tokens[i + 1].line;
                    let end_line = tokens[close + 4].line;
                    if !parsed.has_allow_tag_in_span(start_line, end_line, "raw-value-display")
                        && seen_lines.insert(start_line)
                    {
                        hits.push(Hit {
                            line: start_line,
                            end_line,
                            detail: ".value(...).display()".to_owned(),
                        });
                    }
                }
            }
            continue;
        }
        // Pattern 3: `Value::Variant(...).display()` / `Value::Empty.display()`
        if i + 2 < tokens.len()
            && tokens[i].kind == TokenKind::Ident("Value")
            && tokens[i + 1].kind == TokenKind::ColonColon
            && matches!(tokens[i + 2].kind, TokenKind::Ident(_))
        {
            let mut after = i + 3;
            if after < tokens.len()
                && matches!(
                    tokens[after].kind,
                    TokenKind::Open(Delim::Paren | Delim::Brace)
                )
            {
                if let Some(close) = find_matching_close(tokens, after) {
                    after = close + 1;
                }
            }
            if after + 3 < tokens.len()
                && tokens[after].kind == TokenKind::Dot
                && tokens[after + 1].kind == TokenKind::Ident("display")
                && tokens[after + 2].kind == TokenKind::Open(Delim::Paren)
                && tokens[after + 3].kind == TokenKind::Close(Delim::Paren)
            {
                let start_line = tokens[i].line;
                let end_line = tokens[after + 3].line;
                if !parsed.has_allow_tag_in_span(start_line, end_line, "raw-value-display")
                    && seen_lines.insert(start_line)
                {
                    hits.push(Hit {
                        line: start_line,
                        end_line,
                        detail: "Value::...display()".to_owned(),
                    });
                }
            }
        }
    }

    hits
}

#[test]
fn ui_modules_must_not_call_bare_value_display() {
    let root = repo_root();
    // 面向用户的界面展示模块：禁止对可能含日期/数字格式的单元格值裸调 `Value::display()`
    let guarded_ui_prefixes = [
        "crates/app/src/app_dialogs/",
        "crates/app/src/ribbon/",
        "crates/app/src/pivot_ui.rs",
        "crates/app/src/pivot_desktop.rs",
        "crates/app/src/chart_ui.rs",
        "crates/app/src/comments_panel.rs",
        "crates/app/src/command_palette.rs",
        "crates/app/src/note_editor_dialog.rs",
        "crates/app/src/members_ui.rs",
        "crates/app/src/data_dialogs_ui.rs",
        "crates/app/src/version_history.rs",
        "crates/app/src/templates.rs",
        "crates/app/src/wps_dialogs.rs",
        "crates/app/src/document_sign_ui.rs",
        "crates/app/src/audit_ui.rs",
        "crates/app/src/find_replace.rs",
        "crates/app/src/page_setup.rs",
        "crates/app/src/print_studio.rs",
        "crates/app/src/home_page.rs",
        "crates/app/src/backstage_ui.rs",
        "crates/app/src/small_dialogs/",
        "crates/app/src/doc_io/dialogs.rs",
        "crates/app/src/ctx_menu_ops.rs",
    ];

    let app_src = root.join("crates/app/src");
    let mut files = Vec::new();
    collect_rs_files(&app_src, &mut files);

    let mut violations = Vec::new();
    let mut scanned = 0usize;

    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let guarded = guarded_ui_prefixes.iter().any(|p| {
            if p.ends_with('/') {
                rel.starts_with(p)
            } else {
                rel == *p
            }
        });
        if !guarded {
            continue;
        }
        scanned += 1;
        let content = fs::read_to_string(&path).expect("read ui rs file");
        let parsed = parse_production_source(&content);
        for hit in find_bare_value_display_hits(&parsed) {
            violations.push(format!("{rel}:{}: {}", hit.line, parsed.snippet(hit.line)));
        }
    }

    assert!(
        scanned >= 10,
        "预期扫描到 10+ 个 UI 展示模块，实际仅 {scanned}"
    );
    assert!(
        violations.is_empty(),
        "检测到 UI 展示模块对单元格值裸调 `Value::display()`（请改用 `Workbook::display_cell` 或 `sheetcore::style::format_cell_display`）：\n{}",
        violations.join("\n")
    );
}

use ui_components::find_bare_text_edit_hits;

/// AI 草稿编辑器与普通输入框须共用按控件 ID 隔离的 IME 状态。
/// 键盘事件的行为另由 ai_composer_menu_owns_enter_tab_and_escape_without_sending 验证。
#[test]
fn ai_composer_must_share_text_edit_input_guards() {
    let src = fs::read_to_string(repo_root().join("crates/app/src/ai_agent.rs")).unwrap();
    let parsed = parse_production_source(&src);
    let fields = extract_struct_field_names(&parsed, "AiState").expect("AiState");
    assert!(!fields.contains(&"ime_composing"), "AI 输入框不可另存一份组字状态");
    assert!(
        !parsed.tokens.iter().any(|t| matches!(t.kind, TokenKind::Ident("ImeEvent"))),
        "AI 输入框的候选与上屏事件应交给 ui_kit 统一处理"
    );
}

#[test]
fn bare_text_edit_must_use_ui_kit() {
    assert!(BARE_TEXT_EDIT_BASELINE.is_empty(), "裸输入框已清零，禁止恢复基线额度");
    let observed = &ui_components::audit().text;
    for migrated in [
        "crates/app/src/ai_agent.rs",
        "crates/app/src/app_dialogs/data.rs",
        "crates/app/src/app_dialogs/objects.rs",
        "crates/app/src/audit_ui.rs",
        "crates/app/src/canvas_objects.rs",
        "crates/app/src/chart_ui.rs",
        "crates/app/src/comments_panel.rs",
        "crates/app/src/home_page.rs",
        "crates/app/src/note_editor_dialog.rs",
        "crates/app/src/pivot_desktop.rs",
        "crates/app/src/pivot_ui.rs",
        "crates/app/src/pivot_ui/calc_dialogs.rs",
        "crates/app/src/pivot_ui/grid_filter.rs",
        "crates/app/src/pivot_ui/grid_filter/dialogs.rs",
        "crates/app/src/pivot_ui/slicer_ui.rs",
        "crates/app/src/pivot_ui/wps_interact.rs",
        "crates/app/src/print_studio.rs",
        "crates/app/src/shape_ui.rs",
        "crates/app/src/small_dialogs/cell_sheet.rs",
        "crates/app/src/small_dialogs/review_security.rs",
        "crates/app/src/small_dialogs/what_if_formula.rs",
        "crates/app/src/solver.rs",
        "crates/app/src/spark_edit.rs",
        "crates/app/src/workbook_views.rs",
        "crates/app/src/wps_dialogs.rs",
        "crates/app/src/wps_menus.rs",
    ] {
        assert!(
            !BARE_TEXT_EDIT_BASELINE.iter().any(|&(f, _)| f == migrated),
            "防回流失败：已迁移至 `ui_kit` 的 `{migrated}` 不得重新加入 BARE_TEXT_EDIT_BASELINE"
        );
    }

    enforce_ratchet("bare_text_edit_must_use_ui_kit", BARE_TEXT_EDIT_BASELINE, observed);
}

/// 检测生产代码中回流的分散画布焦点字段或分散右侧栏开关字段（字段访问 / 结构体字段声明 / 结构体字面量）。
fn find_legacy_focus_and_sidebar_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    const BANNED_FIELDS: &[&str] = &[
        "tb_sel",
        "tb_multi_sel",
        "chart_sel",
        "pic_sel",
        "sidebar_open",
        "shape_studio_open",
        "tree_open",
        "recovery_dlg_open",
    ];
    const BANNED_SIDEBAR_OPEN_RECEIVERS: &[&str] = &[
        "comments_panel",
        "version_history",
        "chart_studio",
    ];
    let tokens = &parsed.tokens;
    let mut hits = Vec::new();
    for i in 0..tokens.len() {
        let TokenKind::Ident(ident) = tokens[i].kind else {
            continue;
        };
        if BANNED_FIELDS.contains(&ident) {
            let is_field_access = i > 0 && tokens[i - 1].kind == TokenKind::Dot;
            let is_field_decl_or_init = i + 1 < tokens.len()
                && tokens[i + 1].kind == TokenKind::Colon
                && !(i > 0
                    && matches!(
                        tokens[i - 1].kind,
                        TokenKind::Ident("let") | TokenKind::Ident("mut")
                    ));
            if is_field_access {
                hits.push(Hit {
                    line: tokens[i - 1].line,
                    end_line: tokens[i].line,
                    detail: format!(".{ident}"),
                });
            } else if is_field_decl_or_init {
                hits.push(Hit {
                    line: tokens[i].line,
                    end_line: tokens[i + 1].line,
                    detail: format!("{ident}:"),
                });
            }
        } else if BANNED_SIDEBAR_OPEN_RECEIVERS.contains(&ident)
            && i + 2 < tokens.len()
            && tokens[i + 1].kind == TokenKind::Dot
            && tokens[i + 2].kind == TokenKind::Ident("open")
        {
            hits.push(Hit {
                line: tokens[i].line,
                end_line: tokens[i + 2].line,
                detail: format!("{ident}.open"),
            });
        }
    }
    hits
}

/// 统一画布焦点（`CanvasFocusSlot`）与单一非 AI 右侧栏槽位（`NonAiSidebarSlot`）防回流静态守卫：
/// 1. 禁止生产代码重新声明或访问旧分散焦点/侧栏字段（`tb_sel`/`tb_multi_sel`/`chart_sel`/`pic_sel`/
///    `sidebar_open`/`shape_studio_open`/`tree_open`/`recovery_dlg_open`/`*.open`）；
/// 2. 锁定各状态结构体字段契约，确保 `CanvasFocusSlot` 与 `NonAiSidebarSlot` 为唯一真源。
#[test]
fn legacy_scattered_focus_and_sidebar_fields_must_not_reappear() {
    let root = repo_root();

    let schema_checks: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "crates/app/src/app_state.rs",
            "GridInteractionState",
            &["canvas_focus"],
            &["tb_sel", "tb_multi_sel", "chart_sel", "pic_sel"],
        ),
        (
            "crates/app/src/app_state.rs",
            "AppRuntimeState",
            &["active_non_ai_sidebar"],
            &["tree_open", "recovery_dlg_open"],
        ),
        (
            "crates/app/src/app_state.rs",
            "CollabChartAppDialogsState",
            &[],
            &["shape_studio_open"],
        ),
        ("crates/app/src/pivot_ui.rs", "PivotUiState", &[], &["sidebar_open"]),
        ("crates/app/src/pivot_desktop.rs", "DesktopState", &[], &["open", "sidebar_open"]),
        ("crates/app/src/chart_ui.rs", "ChartStudioState", &[], &["open", "sidebar_open"]),
        ("crates/app/src/comments_panel.rs", "CommentsPanelState", &[], &["open", "sidebar_open"]),
        ("crates/app/src/version_history.rs", "HistoryPanel", &[], &["open", "sidebar_open"]),
    ];

    let mut violations = Vec::new();
    for &(rel, struct_name, required, forbidden) in schema_checks {
        let src = fs::read_to_string(root.join(rel)).expect("read state struct file");
        let parsed = parse_production_source(&src);
        let fields = extract_struct_field_names(&parsed, struct_name)
            .unwrap_or_else(|| panic!("未找到结构体 `{struct_name}`（位于 `{rel}`）"));
        for &req in required {
            if !fields.iter().any(|f| *f == req) {
                violations.push(format!("{rel} struct {struct_name}: 缺失单一真源字段 `{req}`"));
            }
        }
        for &ban in forbidden {
            if fields.iter().any(|f| *f == ban) {
                violations.push(format!("{rel} struct {struct_name}: 禁止回流旧分散字段 `{ban}`"));
            }
        }
    }

    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/app/src"), &mut files);
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read rs file");
        let parsed = parse_production_source(&content);
        for hit in find_legacy_focus_and_sidebar_hits(&parsed) {
            violations.push(format!(
                "{rel}:{} [{}]: {}",
                hit.line,
                hit.detail,
                parsed.snippet(hit.line)
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "发现回流的旧分散画布焦点/侧边栏开关字段，必须统一走 `CanvasFocusSlot` / `NonAiSidebarSlot`（`set_canvas_focus` / `open_non_ai_sidebar` / `close_non_ai_sidebar`）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn legacy_pivot_v1_v2_must_not_reappear() {
    let root = repo_root();
    assert!(
        !root.join("crates/core/src/pivot_parts.rs").exists(),
        "已退场的旧 1 代部件文件 `crates/core/src/pivot_parts.rs` 不得重新出现"
    );

    let banned_patterns: &[(&str, &[TokenKind<'static>])] = &[
        ("pivots_pending", &[TokenKind::Ident("pivots_pending")]),
        ("pivots_pending2", &[TokenKind::Ident("pivots_pending2")]),
        (
            "pub mod pivot_parts;",
            &[
                TokenKind::Ident("pub"),
                TokenKind::Ident("mod"),
                TokenKind::Ident("pivot_parts"),
                TokenKind::Semi,
            ],
        ),
        (
            "fn pivot_dialog(",
            &[
                TokenKind::Ident("fn"),
                TokenKind::Ident("pivot_dialog"),
                TokenKind::Open(Delim::Paren),
            ],
        ),
        (
            "fn pivot2_dialog(",
            &[
                TokenKind::Ident("fn"),
                TokenKind::Ident("pivot2_dialog"),
                TokenKind::Open(Delim::Paren),
            ],
        ),
        (
            "fn apply_pivot2(",
            &[
                TokenKind::Ident("fn"),
                TokenKind::Ident("apply_pivot2"),
                TokenKind::Open(Delim::Paren),
            ],
        ),
        (
            "fn generate_pivot(",
            &[
                TokenKind::Ident("fn"),
                TokenKind::Ident("generate_pivot"),
                TokenKind::Open(Delim::Paren),
            ],
        ),
        (
            "struct SlicerUI",
            &[TokenKind::Ident("struct"), TokenKind::Ident("SlicerUI")],
        ),
        (
            "fn slicer_open(",
            &[
                TokenKind::Ident("fn"),
                TokenKind::Ident("slicer_open"),
                TokenKind::Open(Delim::Paren),
            ],
        ),
        (
            "fn slicer_window(",
            &[
                TokenKind::Ident("fn"),
                TokenKind::Ident("slicer_window"),
                TokenKind::Open(Delim::Paren),
            ],
        ),
        (
            "pub fn attach2(",
            &[
                TokenKind::Ident("pub"),
                TokenKind::Ident("fn"),
                TokenKind::Ident("attach2"),
                TokenKind::Open(Delim::Paren),
            ],
        ),
    ];

    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/core/src"), &mut files);
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read rs file");
        let parsed = parse_production_source(&content);
        let tokens = &parsed.tokens;
        for &(label, pat) in banned_patterns {
            if tokens.len() < pat.len() {
                continue;
            }
            for i in 0..=tokens.len() - pat.len() {
                if pat
                    .iter()
                    .enumerate()
                    .all(|(k, expected)| tokens[i + k].kind == *expected)
                {
                    let line_no = tokens[i].line;
                    violations.push(format!(
                        "{rel}:{line_no} [{label}]: {}",
                        parsed.snippet(line_no)
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "检测到已退场的旧 1 代 / 2 代透视表符号回流（透视表必须统一走 `pivot_engine + pivot_parts2 + pivot_xml + pivot_ui`）：\n{}",
        violations.join("\n")
    );
}

// ============================================================================
// 8. M1-3 Ratchet & Transaction Convergence Guardrail Tests
// ============================================================================

#[test]
fn sheet_get_mut_two_arg_prod_ratchet() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/core/src"), &mut files);
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut observed = Vec::new();
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read rs file");
        if !content.contains("get_mut") {
            continue;
        }
        let parsed = parse_production_source(&content);
        let hits = find_two_arg_sheet_get_mut_hits(&rel, &parsed);
        if !hits.is_empty() {
            observed.push(FileHits {
                rel,
                entries: hits
                    .into_iter()
                    .map(|h| {
                        let snip = parsed.snippet(h.line).to_owned();
                        (h.line, h.detail, snip)
                    })
                    .collect(),
            });
        }
    }

    enforce_ratchet("sheet_get_mut_2arg_prod", SHEET_GET_MUT_2ARG_BASELINE, &observed);
}

#[test]
fn tx_guardrail_no_bypassed_forbidden_undo_or_defined_names() {
    assert_no_bypassed_phase5_undo_or_defined_names();
}

#[test]
fn raw_undo_push_outside_tx_exec_ratchet() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut forbidden_hits = Vec::new();
    let mut observed = Vec::new();
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) || rel == "crates/app/src/tx_exec.rs" {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read app rs file");
        if !content.contains("undo") {
            continue;
        }
        let parsed = parse_production_source(&content);
        let hits = find_raw_undo_push_hits(&parsed);
        if !hits.is_empty() {
            let mut entries = Vec::with_capacity(hits.len());
            for (h, method) in hits {
                let snip = parsed.snippet(h.line).to_owned();
                if FORBIDDEN_PHASE5_UNDO_METHODS.contains(&method.as_str()) {
                    forbidden_hits.push(format!("{rel}:{} [{}]: {snip}", h.line, h.detail));
                }
                entries.push((h.line, h.detail, snip));
            }
            observed.push(FileHits { rel, entries });
        }
    }

    assert!(
        forbidden_hits.is_empty(),
        "严禁在 `tx_exec.rs` 外直接调用 `push_structure/push_chart_edit/push_pivot_edit/push_meta`：\n{}",
        forbidden_hits.join("\n")
    );
    enforce_ratchet("raw_undo_push_outside_tx_exec", RAW_UNDO_PUSH_BASELINE, &observed);
}

#[test]
fn raw_wb_dirty_outside_tx_exec_ratchet() {
    let root = repo_root();
    assert_temp_workbook_only_files_stay_isolated(&root);

    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut observed = Vec::new();
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel)
            || rel == "crates/app/src/tx_exec.rs"
            || TEMP_WORKBOOK_ONLY_FILES.contains(&rel.as_str())
        {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read app rs file");
        if !content.contains("dirty") {
            continue;
        }
        let parsed = parse_production_source(&content);
        let hits = find_raw_wb_dirty_hits(&parsed);
        if !hits.is_empty() {
            observed.push(FileHits {
                rel,
                entries: hits
                    .into_iter()
                    .map(|h| {
                        let snip = parsed.snippet(h.line).to_owned();
                        (h.line, h.detail, snip)
                    })
                    .collect(),
            });
        }
    }

    enforce_ratchet("raw_wb_dirty_outside_tx_exec", RAW_WB_DIRTY_BASELINE, &observed);
}

#[test]
fn app_wb_sheet_mut_prod_ratchet() {
    let root = repo_root();
    assert_temp_workbook_only_files_stay_isolated(&root);

    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut observed = Vec::new();
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) || TEMP_WORKBOOK_ONLY_FILES.contains(&rel.as_str()) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read app rs file");
        if !content.contains("sheet_mut") {
            continue;
        }
        let parsed = parse_production_source(&content);
        let hits = find_wb_sheet_mut_hits(&parsed);
        if !hits.is_empty() {
            observed.push(FileHits {
                rel,
                entries: hits
                    .into_iter()
                    .map(|h| {
                        let snip = parsed.snippet(h.line).to_owned();
                        (h.line, h.detail, snip)
                    })
                    .collect(),
            });
        }
    }

    enforce_ratchet("app_wb_sheet_mut_prod", APP_WB_SHEET_MUT_BASELINE, &observed);
}

// ============================================================================
// 8b. M2 DocSession & SheetApp Lifecycle Convergence Guardrails
// ============================================================================

/// M2-1 冻结的 `SheetApp` 顶层字段上限（9 个 `DocCore` 投影 + `doc` + 8 个高频子域 + 10 个 `app_state` 域）。
const SHEET_APP_TOP_LEVEL_FIELD_CAP: usize = 28;

/// 冻结的 9 个高频单文档核心投影字段，必须与 `doc_session::DocCore` 1:1 对齐。
const FROZEN_DOC_CORE_FIELDS: &[&str] = &[
    "wb",
    "undo",
    "sheet_idx",
    "sel",
    "sel_end",
    "doc_gen",
    "doc_uid",
    "tasks",
    "net",
];

/// 允许驻留在 `SheetApp` 顶层的全部 28 个字段白名单（杜绝新增散装业务字段回流）。
const ALLOWED_SHEET_APP_TOP_LEVEL_FIELDS: &[&str] = &[
    // 9 frozen DocCore projection fields
    "wb",
    "undo",
    "sheet_idx",
    "sel",
    "sel_end",
    "doc_gen",
    "doc_uid",
    "tasks",
    "net",
    // 1 unified per-document state container
    "doc",
    // 8 hot UI/panel sub-domains
    "status",
    "editing",
    "find",
    "ai",
    "pivot_ui",
    "chart_studio",
    "comments_panel",
    "print_studio",
    // 10 lifecycle-grouped app_state domains
    "workspace",
    "app",
    "editor",
    "clipboard",
    "find_jobs",
    "interaction",
    "chrome",
    "dialogs",
    "caches",
    "probes",
];

/// M2 窄接口状态域与业务模块：生产代码对 `SheetApp` 标识符保持严格 0 容忍。
const M2_ZERO_SHEET_APP_MODULES: &[&str] = &[
    "crates/app/src/collab_outbox.rs",
    "crates/app/src/doc_session.rs",
    "crates/app/src/app_state.rs",
    "crates/app/src/find_replace.rs",
    "crates/app/src/fill_ops.rs",
    "crates/app/src/cell_edit_ops.rs",
    "crates/app/src/home_page.rs",
    "crates/app/src/backstage_ui.rs",
    "crates/app/src/headless_probes.rs",
    "crates/app/src/command_palette.rs",
    "crates/app/src/note_editor_dialog.rs",
    "crates/app/src/members_ui.rs",
    "crates/app/src/data_dialogs_ui.rs",
    "crates/app/src/key_dispatch.rs",
    "crates/app/src/small_dialogs/mod.rs",
    "crates/app/src/small_dialogs/workspace_info.rs",
    "crates/app/src/small_dialogs/review_security.rs",
    "crates/app/src/small_dialogs/what_if_formula.rs",
    "crates/app/src/small_dialogs/cell_sheet.rs",
    "crates/app/src/doc_io/mod.rs",
    "crates/app/src/doc_io/open.rs",
    "crates/app/src/doc_io/save.rs",
    "crates/app/src/doc_io/export_import.rs",
    "crates/app/src/doc_io/dialogs.rs",
    "crates/app/src/doc_io/xlinks.rs",
    "crates/app/src/doc_io/tabs.rs",
    "crates/app/src/frame_pipeline.rs",
    "crates/app/src/ctx_menu_ops.rs",
    "crates/app/src/recalc_sched.rs",
    "crates/app/src/structural_ops.rs",
];

/// 既有存量 `impl SheetApp` 生产文件棘轮基线（85 个文件，只减不增；任何新文件默认上限 0）。
const IMPL_SHEET_APP_FILES_BASELINE: &[(&str, usize)] = &[
    ("crates/app/src/ai_agent.rs", 1),
    ("crates/app/src/ai_agent/confirmation.rs", 1),
    ("crates/app/src/ai_agent/sheet_results.rs", 1),
    ("crates/app/src/ai_agent/workbook_commands.rs", 1),
    ("crates/app/src/ai_turn.rs", 1),
    ("crates/app/src/app_dialogs/data.rs", 1),
    ("crates/app/src/app_dialogs/formulas.rs", 1),
    ("crates/app/src/app_dialogs/objects.rs", 1),
    ("crates/app/src/audit_ui.rs", 1),
    ("crates/app/src/autofit.rs", 1),
    ("crates/app/src/border_brush.rs", 1),
    ("crates/app/src/canvas_objects.rs", 1),
    ("crates/app/src/cell_edit.rs", 1),
    ("crates/app/src/cell_images.rs", 1),
    ("crates/app/src/cell_shift.rs", 1),
    ("crates/app/src/chart_ui.rs", 1),
    ("crates/app/src/clipboard.rs", 1),
    ("crates/app/src/clipboard/copy.rs", 1),
    ("crates/app/src/clipboard/notes.rs", 1),
    ("crates/app/src/clipboard/office.rs", 1),
    ("crates/app/src/clipboard/paste.rs", 1),
    ("crates/app/src/clipboard/room_paste.rs", 1),
    ("crates/app/src/clipboard/rules.rs", 1),
    ("crates/app/src/clipboard/sparse.rs", 1),
    ("crates/app/src/clipboard/special.rs", 1),
    ("crates/app/src/clipboard/validation_options.rs", 1),
    ("crates/app/src/collaboration/events.rs", 1),
    ("crates/app/src/collaboration/pivot_sync.rs", 1),
    ("crates/app/src/collaboration/rejoin.rs", 1),
    ("crates/app/src/collaboration/session.rs", 1),
    ("crates/app/src/collaboration/table_filters.rs", 1),
    ("crates/app/src/column_clip.rs", 1),
    ("crates/app/src/command.rs", 1),
    ("crates/app/src/comments_panel.rs", 1),
    ("crates/app/src/context_menu.rs", 1),
    ("crates/app/src/csv_import.rs", 1),
    ("crates/app/src/data_reorder.rs", 1),
    ("crates/app/src/diagnostic_cache.rs", 1),
    ("crates/app/src/document_sign_ui.rs", 1),
    ("crates/app/src/excel_multiselect_export.rs", 1),
    ("crates/app/src/find_navigation.rs", 1),
    ("crates/app/src/format_borders.rs", 1),
    ("crates/app/src/grid/accessibility.rs", 1),
    ("crates/app/src/grid/canvas.rs", 1),
    ("crates/app/src/grid/cells.rs", 1),
    ("crates/app/src/grid/comments.rs", 1),
    ("crates/app/src/grid/editor.rs", 1),
    ("crates/app/src/grid/frozen.rs", 1),
    ("crates/app/src/grid/gestures.rs", 1),
    ("crates/app/src/grid/headers.rs", 1),
    ("crates/app/src/grid/mod.rs", 1),
    ("crates/app/src/grid/overlays.rs", 1),
    ("crates/app/src/grid/page_view.rs", 1),
    ("crates/app/src/grid/retained.rs", 1),
    ("crates/app/src/image_cache.rs", 1),
    ("crates/app/src/layout_drag.rs", 1),
    ("crates/app/src/main.rs", 1),
    ("crates/app/src/native_edit_ui.rs", 1),
    ("crates/app/src/page_setup.rs", 1),
    ("crates/app/src/pivot_desktop.rs", 1),
    ("crates/app/src/pivot_ui.rs", 1),
    ("crates/app/src/pivot_ui/calc_dialogs.rs", 1),
    ("crates/app/src/pivot_ui/filter_pages.rs", 1),
    ("crates/app/src/pivot_ui/grid_filter.rs", 1),
    ("crates/app/src/pivot_ui/options_dialog.rs", 1),
    ("crates/app/src/pivot_ui/report_actions.rs", 1),
    ("crates/app/src/pivot_ui/slicer_ui.rs", 1),
    ("crates/app/src/pivot_ui/wps_interact.rs", 1),
    ("crates/app/src/print_studio.rs", 1),
    ("crates/app/src/recovery/panel.rs", 1),
    ("crates/app/src/ribbon/actions.rs", 1),
    ("crates/app/src/rich_edit.rs", 1),
    ("crates/app/src/selection_stats.rs", 1),
    ("crates/app/src/solver.rs", 1),
    ("crates/app/src/spark_edit.rs", 1),
    ("crates/app/src/table_growth.rs", 1),
    ("crates/app/src/tx_exec.rs", 1),
    ("crates/app/src/validation.rs", 1),
    ("crates/app/src/version_history.rs", 1),
    ("crates/app/src/workbook_views.rs", 1),
    ("crates/app/src/wps_chrome.rs", 1),
    ("crates/app/src/wps_data_tools.rs", 1),
    ("crates/app/src/wps_dialogs.rs", 1),
    ("crates/app/src/wps_menus.rs", 1),
    ("crates/app/src/wps_tools.rs", 1),
];

/// 既有存量仅按参数/路径引用 `SheetApp`（无 `impl SheetApp`）的生产文件清单（10 个文件，只减不增；
/// 任何新建文件一律默认上限 0，彻底杜绝通过自由函数 `fn(&mut SheetApp)` 绕过 `impl SheetApp` 门禁）。
const LEGACY_SHEET_APP_REF_ONLY_FILES: &[&str] = &[
    "crates/app/src/ai_agent/comment_plan.rs",
    "crates/app/src/ai_agent/workbook_commands/analysis_objects.rs",
    "crates/app/src/ai_agent/workbook_commands/object_preparation.rs",
    "crates/app/src/ai_agent/workbook_commands/rules.rs",
    "crates/app/src/ai_sandbox/host_ops.rs",
    "crates/app/src/clipboard/run_history.rs",
    "crates/app/src/office_clipboard/delayed.rs",
    "crates/app/src/palette.rs",
    "crates/app/src/ribbon/ui.rs",
    "crates/app/src/sheet_edit_target.rs",
];

#[test]
fn legacy_parked_doc_must_not_reappear() {
    let root = repo_root();
    let doc_session_path = root.join("crates/app/src/doc_session.rs");
    assert!(
        doc_session_path.exists(),
        "M2 统一文档会话模块 `crates/app/src/doc_session.rs` 缺失"
    );
    let doc_session_src = fs::read_to_string(&doc_session_path).expect("read doc_session.rs");
    let doc_session_parsed = parse_production_source(&doc_session_src);
    for required in ["DocSession", "DocCore", "DocState"] {
        assert!(
            extract_struct_field_names(&doc_session_parsed, required).is_some(),
            "crates/app/src/doc_session.rs 必须定义 `struct {required}`"
        );
    }

    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/core/src"), &mut files);
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read rs file");
        if !content.contains("ParkedDoc") {
            continue;
        }
        let parsed = parse_production_source(&content);
        for hit in find_parked_doc_ident_hits(&parsed) {
            violations.push(format!(
                "{rel}:{} [{}]: {}",
                hit.line,
                hit.detail,
                parsed.snippet(hit.line)
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "检测到已退场的 `ParkedDoc` 符号回流（停放文档必须统一使用 `doc_session::DocSession`）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn sheet_app_top_level_field_ratchet() {
    let root = repo_root();

    // 1. Validate frozen 9-field `DocCore` in doc_session.rs
    let doc_session_src =
        fs::read_to_string(root.join("crates/app/src/doc_session.rs")).expect("read doc_session.rs");
    let doc_session_parsed = parse_production_source(&doc_session_src);
    let doc_core_fields = extract_struct_field_names(&doc_session_parsed, "DocCore")
        .expect("crates/app/src/doc_session.rs must define `struct DocCore`");
    assert_eq!(
        doc_core_fields, FROZEN_DOC_CORE_FIELDS,
        "`DocCore` 9 个高频核心字段已冻结，不得静默增删或改名（避免与 `SheetApp` 顶层投影及 M1 棘轮脱节）"
    );

    // 2. Validate `SheetApp` top-level fields in main.rs
    let main_src =
        fs::read_to_string(root.join("crates/app/src/main.rs")).expect("read main.rs");
    let main_parsed = parse_production_source(&main_src);
    let sheet_app_fields = extract_struct_field_names(&main_parsed, "SheetApp")
        .expect("crates/app/src/main.rs must define `struct SheetApp`");

    let field_set: HashSet<&str> = sheet_app_fields.iter().copied().collect();
    let allowed_set: HashSet<&str> = ALLOWED_SHEET_APP_TOP_LEVEL_FIELDS.iter().copied().collect();

    let missing_core: Vec<&str> = FROZEN_DOC_CORE_FIELDS
        .iter()
        .copied()
        .filter(|f| !field_set.contains(f))
        .collect();
    assert!(
        missing_core.is_empty(),
        "`SheetApp` 顶层缺少冻结的 `DocCore` 投影字段：{missing_core:?}"
    );

    let unexpected: Vec<&str> = sheet_app_fields
        .iter()
        .copied()
        .filter(|f| !allowed_set.contains(f))
        .collect();
    assert!(
        unexpected.is_empty(),
        "`SheetApp` 顶层出现未列入白名单的散装字段（请归属到 `doc_session::DocState` 或 `app_state::*` 子域）：{unexpected:?}"
    );

    let actual = sheet_app_fields.len();
    assert!(
        actual <= SHEET_APP_TOP_LEVEL_FIELD_CAP,
        "`SheetApp` 顶层字段数超限：actual={actual} > cap={SHEET_APP_TOP_LEVEL_FIELD_CAP}（fields={sheet_app_fields:?}）"
    );
    if actual < SHEET_APP_TOP_LEVEL_FIELD_CAP {
        if strict_ratchet_enabled() {
            panic!(
                "严格棘轮模式（CELLAN_ARCH_STRICT_RATCHET=1）检测到 `SheetApp` 顶层字段已进一步收敛（actual={actual} < cap={SHEET_APP_TOP_LEVEL_FIELD_CAP}），请同步收紧 `SHEET_APP_TOP_LEVEL_FIELD_CAP` 与白名单"
            );
        }
        eprintln!(
            "[arch-ratchet] `sheet_app_top_level_fields` 已低于上限（{actual} / {SHEET_APP_TOP_LEVEL_FIELD_CAP}），可及时收紧 `SHEET_APP_TOP_LEVEL_FIELD_CAP`"
        );
    }
}

#[test]
fn no_new_impl_sheet_app_files_ratchet() {
    let root = repo_root();

    // 1. Strict 0 tolerance for `SheetApp` identifier in M2 narrow-interface state modules
    let mut m2_module_violations = Vec::new();
    for &rel in M2_ZERO_SHEET_APP_MODULES {
        let path = root.join(rel);
        assert!(path.exists(), "M2 状态域模块 `{rel}` 缺失");
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read `{rel}`: {e}"));
        let parsed = parse_production_source(&content);
        for hit in find_sheet_app_ident_hits(&parsed) {
            m2_module_violations.push(format!(
                "{rel}:{} [forbidden `SheetApp` in M2 state module]: {}",
                hit.line,
                parsed.snippet(hit.line)
            ));
        }
    }
    assert!(
        m2_module_violations.is_empty(),
        "M2 窄接口模块（M2_ZERO_SHEET_APP_MODULES）生产代码严禁出现 `SheetApp` 标识符（保持窄接口 0 反向耦合）：\n{}",
        m2_module_violations.join("\n")
    );

    // 2. Scan all production files under crates/app/src
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut impl_observed = Vec::new();
    let mut ident_observed = Vec::new();

    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read app rs file");
        if !content.contains("SheetApp") {
            continue;
        }
        let parsed = parse_production_source(&content);

        let impl_hits = find_impl_sheet_app_hits(&parsed);
        if let Some(first) = impl_hits.first() {
            impl_observed.push(FileHits {
                rel: rel.clone(),
                entries: vec![(
                    first.line,
                    format!("impl ... SheetApp ({} block(s))", impl_hits.len()),
                    parsed.snippet(first.line).to_owned(),
                )],
            });
        }

        let ident_hits = find_sheet_app_ident_hits(&parsed);
        if let Some(first) = ident_hits.first() {
            ident_observed.push(FileHits {
                rel,
                entries: vec![(
                    first.line,
                    format!("SheetApp ident ({} ref(s))", ident_hits.len()),
                    parsed.snippet(first.line).to_owned(),
                )],
            });
        }
    }

    enforce_ratchet(
        "impl_sheet_app_prod_files",
        IMPL_SHEET_APP_FILES_BASELINE,
        &impl_observed,
    );

    let mut ident_baseline: Vec<(&str, usize)> =
        Vec::with_capacity(IMPL_SHEET_APP_FILES_BASELINE.len() + LEGACY_SHEET_APP_REF_ONLY_FILES.len());
    ident_baseline.extend_from_slice(IMPL_SHEET_APP_FILES_BASELINE);
    for &rel in LEGACY_SHEET_APP_REF_ONLY_FILES {
        ident_baseline.push((rel, 1));
    }
    enforce_ratchet(
        "sheet_app_ident_prod_files",
        &ident_baseline,
        &ident_observed,
    );
}

// ============================================================================
// 8b. M3c Collaboration Protocol Generation & Hello Flag Governance Ratchet
// ============================================================================

/// `Msg::Hello` 布尔开关棘轮上限（只减不增；基线 14 个 = 12 基线能力 + 2 可选传输能力）。
const SYNC_HELLO_BOOL_FLAG_CAP: usize = 14;

#[test]
fn sync_hello_bool_flag_governance_ratchet() {
    use sheetcore::sync::{
        HELLO_CAPABILITY_REGISTRY, HelloFlagKind, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED,
    };

    // 1. Protocol generation window invariant: always N and at most N - 1.
    assert!(
        PROTOCOL_GEN_CURRENT >= PROTOCOL_GEN_MIN_SUPPORTED,
        "PROTOCOL_GEN_CURRENT ({PROTOCOL_GEN_CURRENT}) must be >= PROTOCOL_GEN_MIN_SUPPORTED ({PROTOCOL_GEN_MIN_SUPPORTED})"
    );
    assert!(
        PROTOCOL_GEN_CURRENT - PROTOCOL_GEN_MIN_SUPPORTED <= 1,
        "协议互操作窗口仅允许相邻两代（N 与 N-1）：current={PROTOCOL_GEN_CURRENT}, min={PROTOCOL_GEN_MIN_SUPPORTED}"
    );

    let root = repo_root();
    let sync_src =
        fs::read_to_string(root.join("crates/core/src/sync.rs")).expect("read crates/core/src/sync.rs");
    let parsed = parse_production_source(&sync_src);

    // 2. All three handshake variants must carry `protocol_gen: u16` and `min_protocol_gen: u16`.
    for variant in ["ChallengeSalt", "Hello", "Welcome"] {
        let fields = extract_enum_variant_fields(&parsed, "Msg", variant)
            .unwrap_or_else(|| panic!("crates/core/src/sync.rs 必须定义 `Msg::{variant} {{ ... }}`"));
        assert!(
            fields.iter().any(|&(name, ty)| name == "protocol_gen" && ty == Some("u16")),
            "Msg::{variant} 必须携带 `protocol_gen: u16` 字段"
        );
        assert!(
            fields.iter().any(|&(name, ty)| name == "min_protocol_gen" && ty == Some("u16")),
            "Msg::{variant} 必须携带 `min_protocol_gen: u16` 字段"
        );
    }

    // 3. Extract all `bool` fields from `Msg::Hello` and verify 1:1 registry coverage & ratchet cap.
    let hello_fields = extract_enum_variant_fields(&parsed, "Msg", "Hello")
        .expect("crates/core/src/sync.rs must define `Msg::Hello { ... }`");
    let actual_bool_flags: Vec<&str> = hello_fields
        .iter()
        .filter_map(|&(name, ty)| (ty == Some("bool")).then_some(name))
        .collect();

    let actual_set: HashSet<&str> = actual_bool_flags.iter().copied().collect();
    let registry_set: HashSet<&str> = HELLO_CAPABILITY_REGISTRY
        .iter()
        .map(|spec| spec.field_name)
        .collect();
    assert_eq!(
        registry_set.len(),
        HELLO_CAPABILITY_REGISTRY.len(),
        "`HELLO_CAPABILITY_REGISTRY` 中存在重复的 field_name 登记"
    );

    let unregistered: Vec<&str> = actual_bool_flags
        .iter()
        .copied()
        .filter(|name| !registry_set.contains(name))
        .collect();
    assert!(
        unregistered.is_empty(),
        "`Msg::Hello` 出现未在 `HELLO_CAPABILITY_REGISTRY` 登记归类的布尔开关（新协议能力必须归入协议代际号或显式登记为可选传输能力）：{unregistered:?}"
    );

    let stale_registry: Vec<&str> = HELLO_CAPABILITY_REGISTRY
        .iter()
        .map(|spec| spec.field_name)
        .filter(|name| !actual_set.contains(name))
        .collect();
    assert!(
        stale_registry.is_empty(),
        "`HELLO_CAPABILITY_REGISTRY` 存在已从 `Msg::Hello` 移除的悬空登记条目，请同步清理：{stale_registry:?}"
    );

    let optional_flags: Vec<&str> = HELLO_CAPABILITY_REGISTRY
        .iter()
        .filter(|spec| matches!(spec.kind, HelloFlagKind::OptionalTransport))
        .map(|spec| spec.field_name)
        .collect();
    assert_eq!(
        optional_flags,
        vec!["binary_v3", "compact_v3"],
        "仅允许真正的可选传输/帧编码能力标记为 OptionalTransport"
    );

    let actual = actual_bool_flags.len();
    assert!(
        actual <= SYNC_HELLO_BOOL_FLAG_CAP,
        "`Msg::Hello` 布尔开关数超限：actual={actual} > cap={SYNC_HELLO_BOOL_FLAG_CAP}（flags={actual_bool_flags:?}）"
    );
    if actual < SYNC_HELLO_BOOL_FLAG_CAP {
        if strict_ratchet_enabled() {
            panic!(
                "严格棘轮模式（CELLAN_ARCH_STRICT_RATCHET=1）检测到 `Msg::Hello` 布尔开关已进一步收敛（actual={actual} < cap={SYNC_HELLO_BOOL_FLAG_CAP}），请同步收紧 `SYNC_HELLO_BOOL_FLAG_CAP`"
            );
        }
        eprintln!(
            "[arch-ratchet] `sync_hello_bool_flags` 已低于上限（{actual} / {SYNC_HELLO_BOOL_FLAG_CAP}），可及时收紧 `SYNC_HELLO_BOOL_FLAG_CAP`"
        );
    }
}

// ============================================================================
// 8c. M5.1 G4 Derived-Value Misuse Guardrail (Collab Broadcast Authored Input)
// ============================================================================

/// G4 协作广播裸 `.get(r, c)` 存量基线（全部生产广播路径已迁移至 `authored_input(` / `input_state(`，全局 0 容忍）。
const COLLAB_BROADCAST_RAW_GET_BASELINE: &[(&str, usize)] = &[];

#[test]
fn collab_broadcast_must_use_authored_input_ratchet() {
    let root = repo_root();
    let app_src = root.join("crates/app/src");
    let mut files = Vec::new();
    collect_rs_files(&app_src, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust sources under {}",
        app_src.display()
    );

    let mut observed = Vec::new();
    let mut sites_by_file = std::collections::BTreeMap::new();
    let mut meta_sites = std::collections::BTreeMap::new();

    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read app rs file");
        if !content.contains("local_set") && !content.contains("broadcast_sheet_meta") {
            continue;
        }
        let parsed = parse_production_source(&content);
        // Include UFCS and references to the raw method. Only the transport
        // and the synchronous FIFO barrier may hold a raw metadata sender.
        let raw = parsed.tokens.iter()
            .filter(|t| matches!(t.kind, TokenKind::Ident("broadcast_sheet_meta")))
            .count();
        if raw > 0 {
            meta_sites.insert(rel.clone(), raw);
        }
        let (sites, hits) = find_collab_broadcast_raw_get_hits(&parsed);
        if sites > 0 {
            sites_by_file.insert(rel.clone(), sites);
        }
        if !hits.is_empty() {
            observed.push(FileHits {
                rel,
                entries: hits
                    .into_iter()
                    .map(|h| {
                        let snip = parsed.snippet(h.line).to_owned();
                        (h.line, h.detail, snip)
                    })
                    .collect(),
            });
        }
    }

    // Detect both a broken scanner and a new hand-written clock allocation
    // outside the outbox, even if the new caller reads authored_input.
    let expected = ["collaboration/events", "data_reorder", "main", "tx_exec"]
        .into_iter().map(|module| (format!("crates/app/src/{module}.rs"), 1usize)).collect();
    assert_eq!(sites_by_file, expected, "新增协作写入应走统一发件箱");
    let expected = [("crates/app/src/net.rs".to_owned(), 2usize),
        ("crates/app/src/collaboration/session.rs".to_owned(), 1usize)].into_iter().collect();
    assert_eq!(meta_sites, expected, "元数据必须通过有序发送或发件箱派发");
    enforce_ratchet(
        "collab_broadcast_raw_get_prod",
        COLLAB_BROADCAST_RAW_GET_BASELINE,
        &observed,
    );
}

// ============================================================================
// 8d. M5.4 G6 Voluntary Exit Guardrail (Unified Session Exit State Machine)
// ============================================================================

/// 词法级扫描生产代码中的 `shutdown_after_flush*` 标识符（含方法调用、UFCS、多行链式调用及定义）。
fn find_shutdown_after_flush_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    let mut hits = Vec::new();
    for tok in &parsed.tokens {
        if let TokenKind::Ident(ident) = tok.kind
            && (ident == "shutdown_after_flush" || ident.starts_with("shutdown_after_flush_"))
        {
            hits.push(Hit {
                line: tok.line,
                end_line: tok.line,
                detail: ident.to_owned(),
            });
        }
    }
    hits
}

/// G6 守卫白名单：生产代码中 `shutdown_after_flush*` 仅允许出现在 `net.rs`（传输层实现）
/// 与 `collaboration/session.rs`（五类主动退出统一状态机的唯一排空出口），严禁任何外部模块裸调。
const ALLOWED_SHUTDOWN_AFTER_FLUSH_FILES: &[&str] = &[
    "crates/app/src/collaboration/session.rs",
    "crates/app/src/net.rs",
];

#[test]
fn collab_voluntary_exit_must_use_unified_session_exit_ratchet() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/core/src"), &mut files);
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut session_sites = 0usize;
    let mut net_sites = 0usize;
    let mut violations = Vec::new();

    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read rs file");
        if !content.contains("shutdown") {
            continue;
        }
        let parsed = parse_production_source(&content);
        // A direct Net::shutdown used to be invisible to this guard. Only
        // transport teardown and involuntary role/disconnect paths may use it.
        if rel.starts_with("crates/app/src/") && rel != "crates/app/src/net.rs" {
            for line in unguarded_shutdown_lines(&parsed, &rel) {
                violations.push(format!("{rel}:{line} [direct shutdown] {}", parsed.snippet(line)));
            }
        }
        let hits = find_shutdown_after_flush_hits(&parsed);
        if hits.is_empty() {
            continue;
        }
        if ALLOWED_SHUTDOWN_AFTER_FLUSH_FILES.contains(&rel.as_str()) {
            if rel == "crates/app/src/collaboration/session.rs" {
                session_sites += hits.len();
            } else if rel == "crates/app/src/net.rs" {
                net_sites += hits.len();
            }
        } else {
            for h in hits {
                violations.push(format!(
                    "{rel}:{} [forbidden bare `{}` outside unified session exit]: {}",
                    h.line,
                    h.detail,
                    parsed.snippet(h.line)
                ));
            }
        }
    }

    assert_eq!(
        session_sites, 1,
        "G6 守卫要求 `crates/app/src/collaboration/session.rs` 恰好保留 1 处统一状态机排空出口，实际为 {session_sites}"
    );
    assert!(
        net_sites >= 1,
        "G6 守卫预期在 `crates/app/src/net.rs` 找到传输层 `shutdown_after_flush*` 实现，实际为 {net_sites}"
    );
    assert!(
        violations.is_empty(),
        "G6 主动退出守卫失败：检测到统一退出状态机外部直接调用 `shutdown_after_flush*`：\n{}",
        violations.join("\n")
    );
}

fn unguarded_shutdown_lines(parsed: &ParsedSource<'_>, rel: &str) -> Vec<usize> {
    let allowed: &[&str] = match rel {
        "crates/app/src/collaboration/session.rs" => &[
            "flush_and_shutdown_session_net", "demote_parked_conflicting_host",
            "demote_conflicting_host", "handle_protocol_mismatch_rejection", "finish_guest_promotion",
        ],
        "crates/app/src/collaboration/events.rs" => &["poll_net"],
        _ => &[],
    };
    let t = &parsed.tokens;
    let mut end = None;
    let mut bad = Vec::new();
    for (i, tok) in t.iter().enumerate() {
        if tok.kind == TokenKind::Ident("fn")
            && let Some(Token { kind: TokenKind::Ident(name), .. }) = t.get(i + 1)
            && allowed.contains(name)
        {
            end = t[i+2..].iter().position(|x| x.kind == TokenKind::Open(Delim::Brace))
                .and_then(|offset| find_matching_close(t, i+2+offset));
        }
        if tok.kind == TokenKind::Ident("shutdown") && i > 0
            && (t[i-1].kind == TokenKind::ColonColon
                || (t[i-1].kind == TokenKind::Dot
                    && t.get(i+1).is_some_and(|x| x.kind == TokenKind::Open(Delim::Paren))
                    && t.get(i+2).is_some_and(|x| x.kind == TokenKind::Close(Delim::Paren))))
            && end.is_none_or(|last| i > last)
        {
            bad.push(tok.line);
        }
    }
    bad
}

#[test]
fn g6_guard_engine_detects_shutdown_after_flush_and_ignores_comments_strings_tests() {
    let src = r##"
fn prod_bad(net: Net) {
    // net.shutdown_after_flush();
    let _s = "shutdown_after_flush_with_timeout";
    let _raw = r#"net.shutdown_after_flush()"#;
    net
        .shutdown_after_flush();
    Net::
        shutdown_after_flush_with_timeout(&net, timeout, 0, 1);
}

#[cfg(test)]
mod tests {
    fn allowed_in_test(net: Net) {
        net.shutdown_after_flush();
        net.shutdown_after_flush_with_timeout(timeout, 0, 1);
    }
}
"##;
    let parsed = parse_production_source(src);
    let hits = find_shutdown_after_flush_hits(&parsed);
    assert_eq!(
        hits.len(),
        2,
        "G6 词法扫描应精确检出 2 处生产调用并忽略注释/字符串/测试块，实际：{hits:?}"
    );
    assert_eq!(hits[0].detail, "shutdown_after_flush");
    assert_eq!(hits[1].detail, "shutdown_after_flush_with_timeout");
    let direct = parse_production_source(
        "fn demote_conflicting_host() { n.shutdown(); }\nfn leave_session() { Net::shutdown(n); }",
    );
    assert_eq!(unguarded_shutdown_lines(&direct, "crates/app/src/collaboration/session.rs"), [2]);
    assert_eq!(unguarded_shutdown_lines(&direct, "crates/app/src/doc_io/tabs.rs"), [1, 2]);
}

// ============================================================================
// 8e. M5.5 Migrated Family Zero-Backflow & Compile-Time Visibility Lock Ratchet
// ============================================================================

/// M5.3 / M5.4 已完成闭环迁移的业务家族模块前缀与文件清单：
/// 在 `RAW_UNDO_PUSH_BASELINE` 与 `RAW_WB_DIRTY_BASELINE` 中必须永久保持 0 豁免。
const M5_ZERO_RAW_BYPASS_FILES: &[&str] = &[
    "crates/app/src/clipboard.rs",
    "crates/app/src/clipboard/copy.rs",
    "crates/app/src/clipboard/notes.rs",
    "crates/app/src/clipboard/office.rs",
    "crates/app/src/clipboard/paste.rs",
    "crates/app/src/clipboard/rules.rs",
    "crates/app/src/clipboard/run_history.rs",
    "crates/app/src/clipboard/sparse.rs",
    "crates/app/src/clipboard/special.rs",
    "crates/app/src/column_clip.rs",
    "crates/app/src/fill_ops.rs",
    "crates/app/src/find_navigation.rs",
    "crates/app/src/find_replace.rs",
    "crates/app/src/collab_outbox.rs",
];

/// 检查生产源码中指定 `struct Name { ... }` 是否全部字段均严格私有（无任何 `pub` / `pub(...)` 字段）。
fn assert_struct_fields_strictly_private(
    parsed: &ParsedSource<'_>,
    rel: &str,
    struct_name: &str,
    must_be_private_struct: bool,
) {
    let tokens = &parsed.tokens;
    let mut found = false;
    for i in 0..tokens.len().saturating_sub(2) {
        if tokens[i].kind != TokenKind::Ident("struct")
            || tokens[i + 1].kind != TokenKind::Ident(struct_name)
        {
            continue;
        }
        found = true;
        if must_be_private_struct {
            let mut k = i;
            let mut has_pub = false;
            while k > 0 {
                k -= 1;
                if tokens[k].kind == TokenKind::Ident("pub") {
                    has_pub = true;
                    break;
                }
                if matches!(
                    tokens[k].kind,
                    TokenKind::Semi | TokenKind::Close(Delim::Brace) | TokenKind::Close(Delim::Bracket)
                ) {
                    break;
                }
            }
            assert!(
                !has_pub,
                "{rel}:{}: `struct {struct_name}` 必须保持模块内严格私有，禁止加 `pub` / `pub(crate)`",
                tokens[i].line
            );
        }
        let mut j = i + 2;
        while j < tokens.len() && tokens[j].kind != TokenKind::Open(Delim::Brace) {
            j += 1;
        }
        assert!(
            j < tokens.len(),
            "{rel}: 未找到 `struct {struct_name}` 的字段体"
        );
        let close = find_matching_close(tokens, j).expect("struct closing brace");
        let mut depth = 0usize;
        let mut p = j + 1;
        while p < close {
            match tokens[p].kind {
                TokenKind::Open(_) => depth += 1,
                TokenKind::Close(_) => depth = depth.saturating_sub(1),
                TokenKind::Ident("pub") if depth == 0 => {
                    panic!(
                        "{rel}:{}: `struct {struct_name}` 检测到公开字段（禁止暴露内部类型态/队列字段）: {}",
                        tokens[p].line,
                        parsed.snippet(tokens[p].line)
                    );
                }
                _ => {}
            }
            p += 1;
        }
        break;
    }
    assert!(found, "{rel}: 未找到预期 `struct {struct_name}`");
}

/// 检查生产源码中指定 `fn name(` 定义必须保持模块内严格私有（非 `pub` / `pub(crate)`）。
fn assert_fn_strictly_private(parsed: &ParsedSource<'_>, rel: &str, fn_name: &str) {
    let tokens = &parsed.tokens;
    let mut found = false;
    for i in 0..tokens.len().saturating_sub(2) {
        if tokens[i].kind != TokenKind::Ident("fn")
            || tokens[i + 1].kind != TokenKind::Ident(fn_name)
        {
            continue;
        }
        found = true;
        let mut k = i;
        while k > 0 {
            k -= 1;
            if tokens[k].kind == TokenKind::Ident("pub") {
                panic!(
                    "{rel}:{}: `fn {fn_name}` 必须保持模块内严格私有，禁止对外暴露绕行入口: {}",
                    tokens[i].line,
                    parsed.snippet(tokens[i].line)
                );
            }
            if matches!(
                tokens[k].kind,
                TokenKind::Semi
                    | TokenKind::Open(Delim::Brace)
                    | TokenKind::Close(Delim::Brace)
                    | TokenKind::Close(Delim::Bracket)
            ) {
                break;
            }
        }
        break;
    }
    assert!(found, "{rel}: 未找到预期私有函数 `fn {fn_name}`");
}

#[test]
fn m5_migrated_families_and_visibility_boundary_ratchet() {
    // 1. 显式防回流：M5.3 / M5.4 已闭环迁移的所有业务家族模块不得再出现在裸 undo / 裸 dirty 白名单中
    for &file in M5_ZERO_RAW_BYPASS_FILES {
        assert!(
            !RAW_UNDO_PUSH_BASELINE.iter().any(|&(f, _)| f == file),
            "防回流失败：已迁移模块 `{file}` 不允许重新加入 RAW_UNDO_PUSH_BASELINE"
        );
        assert!(
            !RAW_WB_DIRTY_BASELINE.iter().any(|&(f, _)| f == file),
            "防回流失败：已迁移模块 `{file}` 不允许重新加入 RAW_WB_DIRTY_BASELINE"
        );
    }
    for file in ["crates/app/src/wps_menus.rs", "crates/app/src/wps_tools.rs"] {
        assert!(
            !RAW_UNDO_PUSH_BASELINE.iter().any(|&(f, _)| f == file),
            "防回流失败：已完成填充收口的 `{file}` 不允许重新加入 RAW_UNDO_PUSH_BASELINE"
        );
    }

    // 2. 编译期边界锁死：`tx_exec.rs` 与 `collab_outbox.rs` 核心类型态字段与私有提交入口严禁泄漏可见性
    let root = repo_root();
    let tx_rel = "crates/app/src/tx_exec.rs";
    let tx_src = fs::read_to_string(root.join(tx_rel)).expect("read tx_exec.rs");
    let tx_parsed = parse_production_source(&tx_src);
    assert_struct_fields_strictly_private(&tx_parsed, tx_rel, "CommitGuard", true);
    assert_struct_fields_strictly_private(&tx_parsed, tx_rel, "PreparedEdit", false);
    assert_struct_fields_strictly_private(&tx_parsed, tx_rel, "ReplacementGuard", false);
    assert_struct_fields_strictly_private(&tx_parsed, tx_rel, "PreparedReplacement", false);
    assert_fn_strictly_private(&tx_parsed, tx_rel, "finalize_local_commit");
    assert_fn_strictly_private(&tx_parsed, tx_rel, "broadcast_tx_collab_sync");
    assert_fn_strictly_private(&tx_parsed, tx_rel, "prepare_cell_batch_edit");
    assert_fn_strictly_private(&tx_parsed, tx_rel, "commit_prepared_edit");
    assert_fn_strictly_private(&tx_parsed, tx_rel, "commit_action_with_refs_and_sync");

    let outbox_rel = "crates/app/src/collab_outbox.rs";
    let outbox_src = fs::read_to_string(root.join(outbox_rel)).expect("read collab_outbox.rs");
    let outbox_parsed = parse_production_source(&outbox_src);
    assert_struct_fields_strictly_private(&outbox_parsed, outbox_rel, "CollabOutbox", false);
    assert_struct_fields_strictly_private(&outbox_parsed, outbox_rel, "OutboxChunk", false);
}

// ============================================================================
// M6. New app code must use a narrow editing interface. Pin every legacy
// exception to its original owner and location, not just a per-file count.
// ============================================================================

const M6_SELECTION: &str = "crates/app/src/selection_edit.rs";
const M6_GUARDS: &str = "crates/app/src/arch_guard_tests.rs";
const M6_RECALC_HOST: &str = "crates/app/src/recalc_sched.rs";

#[derive(Debug)]
struct M6Site {
    first: usize,
    last: usize,
    owner: String,
    rule: &'static str,
}

fn m6_sites(src: &str, selection: bool) -> Vec<M6Site> {
    m6_sites_with_options(src, selection, false)
}

fn m6_sites_with_options(src: &str, selection: bool, allow_core_recalc: bool) -> Vec<M6Site> {
    use TokenKind::*;
    let parsed = parse_production_source(src);
    let t = &parsed.tokens;
    let kind = |i: usize| t.get(i).map(|token| token.kind);
    let mut types: HashSet<&str> = ["Workbook", "Sheet", "UndoStack", "Net", "SheetApp"].into();
    // Resolve local imports such as `use sheetcore::model::Sheet as Grid`.
    for window in t.windows(3) {
        if let [Ident(name), Ident("as"), Ident(alias)] = [window[0].kind, window[1].kind, window[2].kind]
            && types.contains(name)
        {
            types.insert(alias);
        }
    }
    for (i, w) in t.windows(3).enumerate() {
        if let [Ident("type"), Ident(alias), Eq] = [w[0].kind, w[1].kind, w[2].kind]
            && t[i + 3..].iter().take_while(|tok| tok.kind != Semi)
                .any(|tok| matches!(tok.kind, Ident(ty) if types.contains(ty)))
        {
            types.insert(alias);
        }
    }
    let mut sites = Vec::new();
    let mut owners = Vec::new();
    let mut start = 0;
    for (i, token) in t.iter().enumerate() {
        match token.kind {
            Open(Delim::Brace) => {
                let head = &t[start..i];
                let owner = head.iter().position(|tok| matches!(tok.kind, Ident("mod" | "impl" | "trait" | "fn")))
                    .map(|n| head[n..].iter().map(|tok| format!("{:?}", tok.kind)).collect::<String>());
                owners.push(owner);
                start = i + 1;
            }
            Close(Delim::Brace) => { owners.pop(); start = i + 1; }
            Semi => start = i + 1,
            _ => {}
        }
        let Ident(name) = token.kind else { continue };
        let prev = i.checked_sub(1).and_then(kind);
        let receiver = i.checked_sub(2).and_then(kind);
        let mut record = |end: usize, rule| sites.push(M6Site {
            first: token.line,
            last: t[end].line,
            owner: owners.iter().flatten().map(String::as_str).collect(),
            rule,
        });
        if selection && (types.contains(name) || matches!(name, "WorkbookTx" | "DocSession" | "DocCore")) {
            record(i, "selection_edit must depend only on SelectionEditHost");
        }
        if name == "mut" && (matches!(prev, Some(OtherPunct('&' | '*')))
            || (prev == Some(Lifetime) && receiver == Some(OtherPunct('&'))))
        {
            let mut j = i + 1;
            while matches!(kind(j), Some(ColonColon | Open(Delim::Bracket | Delim::Paren))) { j += 1; }
            while matches!(kind(j), Some(Ident(_))) && kind(j + 1) == Some(ColonColon) { j += 2; }
            if matches!(kind(j), Some(Ident(ty)) if types.contains(ty)) {
                record(j, "mutable access to application or workbook state");
            }
            // Also catch inferred references passed to another helper. A
            // transaction staging the style table may borrow `self.wb.styles`.
            while kind(j + 1) == Some(Dot) && matches!(kind(j + 2), Some(Ident(_))) {
                j += 2;
            }
            if matches!(kind(j), Some(Ident("wb" | "undo" | "net" | "sheets")))
                && !matches!(kind(j + 1), Some(Open(Delim::Paren)))
            {
                record(j, "mutable borrow of live application state");
            }
        }
        if matches!(name, "dirty" | "doc_gen")
            && (kind(i + 1) == Some(Eq)
                || (matches!(kind(i + 1), Some(OtherPunct('+' | '-' | '|' | '&' | '^'))) && kind(i + 2) == Some(Eq)))
            && (prev == Some(Dot) || prev == Some(OtherPunct('*')))
        {
            record(i + 1, "manual dirty/doc_gen update");
        }
        if kind(i + 1) != Some(Open(Delim::Paren)) || prev == Some(Ident("fn")) { continue; }
        let method = prev == Some(Dot);
        let ufcs = prev == Some(ColonColon) && matches!(receiver, Some(Ident(ty)) if types.contains(ty));
        let sheet_write = match name {
            "set" | "set_style" => Some(3),
            "remove" => Some(2),
            "set_with_dynamic_declaration" => Some(4),
            "set_dynamic_formula_declaration" => Some(3),
            "sheet_mut" => Some(1),
            _ => None,
        };
        if let Some(arity) = sheet_write
            && (method || ufcs)
            && let Some((argc, end)) = count_call_args(t, i + 1)
            && argc == arity + usize::from(ufcs)
        {
            record(end, "direct sheet mutation");
        }
        let undo = matches!(name, "undo" | "redo" | "undo_workbook" | "redo_workbook"
            | "push_tx" | "push_cow_batch" | "push_prepared" | "push_prepared_cow_batch")
            || ((name == "push" || name.starts_with("push_"))
                && matches!(receiver, Some(Ident("undo" | "history" | "UndoStack"))));
        let is_core_recalc_call = allow_core_recalc
            && name.starts_with("recalc_")
            && i >= 4
            && kind(i - 4) == Some(Ident("sheetcore"))
            && kind(i - 3) == Some(ColonColon)
            && kind(i - 2) == Some(Ident("formula"))
            && kind(i - 1) == Some(ColonColon);
        let effect = (!is_core_recalc_call
            && (name == "recalc" || name.starts_with("recalc_") || name.starts_with("recalculate")))
            || name == "broadcast" || name.starts_with("broadcast_") || name.starts_with("queue_or_broadcast_");
        if (undo && (method || ufcs)) || effect {
            record(find_matching_close(t, i + 1).unwrap_or(i), "manual undo, recalculation or broadcast");
        }
    }
    sites
}

// Git returns zero-context ranges. An inserted call must fail even when the same
// expression was removed from another impl, or a file's total stayed constant.
fn m6_added_sites(before: &str, after: &str, diff: &str) -> Vec<M6Site> {
    m6_added_sites_with_options(before, after, diff, false)
}

fn m6_added_sites_with_options(
    before: &str,
    after: &str,
    diff: &str,
    allow_core_recalc: bool,
) -> Vec<M6Site> {
    fn range(text: &str) -> (usize, usize) {
        let (start, count) = text[1..].split_once(',').unwrap_or((&text[1..], "1"));
        let n: usize = count.parse().expect("git hunk length");
        let first = start.parse::<usize>().expect("git hunk start") + usize::from(n == 0);
        (first, first + n)
    }
    let hunks: Vec<_> = diff.lines().filter_map(|line| {
        let mut parts = line.strip_prefix("@@ ")?.split_whitespace();
        Some((range(parts.next().unwrap()), range(parts.next().unwrap())))
    }).collect();
    let mut old = HashMap::new();
    for h in m6_sites_with_options(before, false, allow_core_recalc) {
        *old.entry((h.first, h.owner, h.rule)).or_insert(0usize) += 1;
    }
    m6_sites_with_options(after, false, allow_core_recalc).into_iter().filter(|h| {
        let mut old_line = h.first;
        for &((_, old_end), (start, end)) in &hunks {
            if h.last < start { break; }
            if h.first < end { return true; }
            old_line = old_end + (h.first - end);
        }
        let allowance = old.entry((old_line, h.owner.clone(), h.rule)).or_default();
        if *allowance == 0 { return true; }
        *allowance -= 1;
        false
    }).collect()
}

fn m6_try_git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .map_err(|e| format!("run git {args:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("git output must be UTF-8: {e}"))
}

pub(crate) fn m6_base_git_fallback(root: &Path) -> Option<String> {
    // Standalone source archives may not have a Git history (or may be unpacked
    // beneath an unrelated parent repository). Require `.git` at `root` itself
    // (directory in primary clones or pointer file in git worktrees).
    if !root.join(".git").exists() {
        return None;
    }
    // CI passes an explicit base via CELLAN_ARCH_DIFF_BASE and fails closed if missing.
    let probe = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let sha = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
    };
    probe(&["merge-base", "HEAD", "origin/main"]).or_else(|| probe(&["rev-parse", "--verify", "HEAD^"]))
}

pub(crate) fn m6_base_with_override(
    root: &Path,
    explicit_base: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(base) = explicit_base {
        if base.len() == 40 && base.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(Some(base.to_owned()));
        }
        return Err("CELLAN_ARCH_DIFF_BASE must be a full commit ID".to_owned());
    }
    Ok(m6_base_git_fallback(root))
}

fn m6_relaxed_caps(before: &str, table: &str, current: &[(&str, usize)]) -> Vec<String> {
    // The existing ratchets store one ("path", limit) literal per line. Compare
    // their compiled values to Git so changing both code and caps cannot pass.
    let body = before.split_once(&format!("const {table}:")).expect("missing baseline table").1
        .split_once(';').expect("unterminated baseline table").0;
    let limits: HashMap<_, _> = body.lines().filter_map(|line| {
        let line = line.trim().strip_prefix("(\"")?;
        let (file, cap) = line.split_once("\",")?;
        Some((file, cap.split_once(')')?.0.trim().parse::<usize>().expect("numeric cap")))
    }).collect();
    current.iter().filter_map(|&(path, cap)| {
        let was = limits.get(path).copied().unwrap_or(0);
        (cap > was).then(|| format!("{table}: {path} {was} -> {cap}"))
    }).collect()
}

fn m6_verify_caps(before: &str) {
    let tables = [
        ("SHEET_GET_MUT_2ARG_BASELINE", SHEET_GET_MUT_2ARG_BASELINE),
        ("RAW_UNDO_PUSH_BASELINE", RAW_UNDO_PUSH_BASELINE),
        ("RAW_WB_DIRTY_BASELINE", RAW_WB_DIRTY_BASELINE),
        ("APP_WB_SHEET_MUT_BASELINE", APP_WB_SHEET_MUT_BASELINE),
        ("IMPL_SHEET_APP_FILES_BASELINE", IMPL_SHEET_APP_FILES_BASELINE),
        ("COLLAB_BROADCAST_RAW_GET_BASELINE", COLLAB_BROADCAST_RAW_GET_BASELINE),
    ];
    for (table, current) in tables {
        let raised = m6_relaxed_caps(before, table, current);
        assert!(raised.is_empty(), "M6 forbids increasing existing caps: {raised:?}");
    }
    for (name, cap) in [
        ("SHEET_APP_TOP_LEVEL_FIELD_CAP", SHEET_APP_TOP_LEVEL_FIELD_CAP),
        ("SYNC_HELLO_BOOL_FLAG_CAP", SYNC_HELLO_BOOL_FLAG_CAP),
    ] {
        let was = before.split_once(&format!("const {name}:")).unwrap().1
            .split_once('=').unwrap().1.split_once(';').unwrap().0.trim().parse::<usize>().unwrap();
        assert!(cap <= was, "{name} increased from {was} to {cap}");
    }
}

// A filename ending in _tests.rs alone is not a production exemption. A test
// module can have unannotated fixture helpers because its parent gates the mod.
fn m6_test_module(parent: &str, name: &str) -> bool {
    let declared = |tokens: &[Token<'_>]| tokens.windows(3).any(|w| {
        w[0].kind == TokenKind::Ident("mod") && w[1].kind == TokenKind::Ident(name)
            && w[2].kind == TokenKind::Semi
    });
    let (raw, _) = tokenize_rust(parent);
    declared(&raw) && !declared(&strip_test_items(raw))
}

fn m6_test_file(root: &Path, path: &str) -> bool {
    if !is_test_only_file(path) { return false; }
    let file = root.join(path);
    let name = file.file_stem().unwrap().to_str().unwrap();
    let dir = file.parent().unwrap();
    [dir.join("main.rs"), dir.join("mod.rs"), dir.with_extension("rs"), dir.join("lib.rs")]
        .iter().filter_map(|owner| fs::read_to_string(owner).ok())
        .any(|owner| m6_test_module(&owner, name))
}

#[test]
fn m6_guard_selection_edit_boundary() {
    let root = repo_root();
    let src = fs::read_to_string(root.join(M6_SELECTION)).expect("read selection_edit.rs");
    let sites = m6_sites(&src, true);
    assert!(sites.is_empty(), "{M6_SELECTION}: {sites:?}");
    let parsed = parse_production_source(&src);
    for (kind, name) in [("trait", "SelectionEditHost"), ("enum", "SelectionEdit")] {
        assert!(parsed.tokens.windows(2).any(|w| w[0].kind == TokenKind::Ident(kind)
            && w[1].kind == TokenKind::Ident(name)), "{M6_SELECTION} must define {kind} {name}");
    }
}

pub(crate) fn m6_incremental_admission_for_root(
    root: &Path,
    explicit_base: Option<&str>,
) -> Result<bool, String> {
    let Some(base) = m6_base_with_override(root, explicit_base)? else {
        eprintln!("No Git reference available for standalone M6 incremental checks");
        return Ok(false);
    };
    let dir = "crates/app/src";
    let changed = m6_try_git(
        root,
        &["diff", "--no-renames", "--diff-filter=AMT", "--name-status", "-z", &base, "--", dir],
    )?;
    let untracked = m6_try_git(
        root,
        &["ls-files", "--others", "--exclude-standard", "-z", "--", dir],
    )?;
    let mut files = BTreeMap::new();
    let mut parts = changed.split_terminator('\0');
    while let Some(status) = parts.next() {
        files.insert(parts.next().expect("git path"), status == "A");
    }
    for path in untracked.split_terminator('\0') {
        files.insert(path, true);
    }
    let mut failures = Vec::new();
    for (path, new) in files {
        if path == M6_GUARDS {
            m6_verify_caps(&m6_try_git(root, &["show", &format!("{base}:{path}")])?);
        }
        if !path.ends_with(".rs") || m6_test_file(root, path) { continue; }
        let src = fs::read_to_string(root.join(path))
            .map_err(|e| format!("read changed Rust file {path}: {e}"))?;
        let allow_core_recalc = path == M6_RECALC_HOST;
        let sites = if new {
            m6_sites_with_options(&src, false, allow_core_recalc)
        } else {
            let old = m6_try_git(root, &["show", &format!("{base}:{path}")])?;
            let diff = m6_try_git(
                root,
                &[
                    "diff", "--no-color", "--no-ext-diff", "--no-textconv",
                    "--no-renames", "--unified=0", &base, "--", path,
                ],
            )?;
            m6_added_sites_with_options(&old, &src, &diff, allow_core_recalc)
        };
        for site in sites {
            failures.push(format!("{path}:{}: {}", site.first, site.rule));
        }
    }
    if !failures.is_empty() {
        return Err(format!(
            "M6: route edits through the transaction host\n{}",
            failures.join("\n")
        ));
    }
    Ok(true)
}

#[test]
fn m6_guard_app_incremental_admission() {
    let root = repo_root();
    let explicit = std::env::var("CELLAN_ARCH_DIFF_BASE").ok();
    if let Err(err) = m6_incremental_admission_for_root(&root, explicit.as_deref()) {
        panic!("{err}");
    }
}

#[test]
fn m6_guard_rejects_raw_access_and_side_effects() {
    for bad in [
        "fn edit(wb: &'a mut sheetcore::Workbook) {}",
        "use sheetcore::Sheet as Grid; fn edit(x: &mut Grid) {}",
        "type Book = sheetcore::Workbook; fn edit(wb: &mut Book) {}",
        "fn edit(history: &mut sheetcore::undo::UndoStack) {}",
        "struct Host<'s> { n: &'s mut crate::net::Net }",
        "fn f() { raw(&mut self.wb); }",
        "fn f() { leak(&mut app.wb.sheets[0]); }",
        "fn f() { target.set(r, c, nested(a, b)); }",
        "fn f() { target.remove(r, c); }",
        "fn f() { Sheet::set_style(sh, r, c, id); }",
        "fn f() { wb.dirty = true; }",
        "fn f() { self.doc_gen += 1; }",
        "fn f() { self.undo\n.push_prepared(action); }",
        "fn f() { sheetcore::formula::recalc_all_force(wb); }",
        "fn f() { net.broadcast_sheet_meta(si, ops); }",
    ] {
        assert!(!m6_sites(bad, false).is_empty(), "unguarded production statement: {bad}");
    }
    let safe = r##"
        // wb.dirty = true;
        #[cfg(test)] mod fixtures { fn sample(s: &mut Sheet) { s.remove(0, 0); } }
        fn apply(host: &mut impl SelectionEditHost) {
            let _ = r#"sheet.set(r,c,v)"#;
            items.remove(&key);
            cache.set(key, value);
            host.transform_plain_text(label, str::to_uppercase);
        }
    "##;
    assert!(m6_sites(safe, true).is_empty());
    assert!(!m6_sites("fn bypass(app: &SheetApp) {}", true).is_empty());
    assert!(m6_test_module("#[cfg(test)] mod edit_contract_tests;", "edit_contract_tests"));
    assert!(!m6_test_module("mod feature_tests;", "feature_tests"));
    // Narrow host exemption: only `sheetcore::formula::recalc_*` is permitted when `allow_core_recalc`
    // is true (`recalc_sched.rs`); all other mutations, broadcasts, and non-core recalc calls stay rejected.
    assert!(m6_sites_with_options("fn f() { sheetcore::formula::recalc_interactive_plan_with_viewport(wb); }", false, true).is_empty());
    assert!(!m6_sites_with_options("fn f() { self.recalc_all_and_deps_adaptive(); }", false, true).is_empty());
    assert!(!m6_sites_with_options("fn f() { wb.dirty = true; }", false, true).is_empty());
    assert!(!m6_sites_with_options("fn f() { net.broadcast_sheet_meta(si, ops); }", false, true).is_empty());
}

#[test]
fn m6_guard_rejects_relocated_writes_and_relaxed_caps() {
    let old = "impl A {\n fn x() {\n  sh.set(r,c,value);\n }\n}";
    let moved = old.replace("impl A", "impl B");
    assert_eq!(m6_added_sites(old, &moved, "@@ -1 +1 @@").len(), 1);
    assert_eq!(m6_added_sites(old, old, "@@ -3 +3 @@").len(), 1);
    assert!(m6_added_sites(old, &format!("// doc\n{old}"), "@@ -0,0 +1 @@").is_empty());
    let caps = "const LIMITS: &[(&str, usize)] = &[\n (\"old.rs\", 2),\n];";
    assert!(m6_relaxed_caps(caps, "LIMITS", &[("old.rs", 1)]).is_empty());
    assert_eq!(m6_relaxed_caps(caps, "LIMITS", &[("old.rs", 3), ("new.rs", 1)]).len(), 2);
}

// ============================================================================
// 9. Parser, Matcher & Ratchet Engine Self-Tests
// ============================================================================

#[test]
fn guard_engine_detects_multiline_calls_across_all_rules() {
    let src = r#"
fn sample_mutations(sh: &mut Sheet, app: &mut SheetApp, path: &std::path::Path) {
    let _ = path.display();
    let _ = sh.get_mut();
    let _ = sh.get_mut(0);
    let _ = sh.get_mut(idx,);
    let _ = sh.get_mut(1, 2, 3);

    let _ = sh
        .get_mut(
            compute_row(a, b),
            col,
        );
    let _ = Sheet::
        get_mut(
            sh,
            r,
            c,
        );

    app
        .undo
        .push_cow_batch(
            "batch",
            0,
        );
    app
        .undo
        .push_meta(
            meta,
        );

    if app.wb.dirty == true {
        app.wb.dirty = false;
    }
    app.wb
        .dirty
        =
        true;

    app.wb
        .sheet_mut(
            0,
        )
        .set(0, 0, cell);

    app.wb
        .names
        .push(
            entry,
        );
    app.wb
        .names
        .remove(
            0,
        );

    let _ = cell
        .value
        .display();
    let _ = sh
        .value(0, 0)
        .display();
    let _ = Value::Number(1.0)
        .display();
}
"#;

    let parsed = parse_production_source(src);

    let get_mut_hits = find_two_arg_sheet_get_mut_hits("crates/core/src/sample.rs", &parsed);
    assert_eq!(get_mut_hits.len(), 2, "expected 2 multiline Sheet::get_mut hits, got {get_mut_hits:?}");
    assert_eq!(get_mut_hits[0].detail, ".get_mut(r, c)");
    assert_eq!(get_mut_hits[1].detail, "Sheet::get_mut(...)");

    // `self.cells.get_mut(r, c)` inside model.rs is internal Store delegation; other receivers still trigger.
    let model_src = "fn m(&mut self, other: &mut Sheet) { let _ = self.cells.get_mut(0, 1); let _ = other.get_mut(0, 1); }";
    let model_parsed = parse_production_source(model_src);
    let model_hits = find_two_arg_sheet_get_mut_hits("crates/core/src/model.rs", &model_parsed);
    assert_eq!(model_hits.len(), 1, "only non-cells receiver in model.rs should be flagged");

    let undo_hits = find_raw_undo_push_hits(&parsed);
    assert_eq!(undo_hits.len(), 2, "expected 2 multiline undo.push* hits, got {undo_hits:?}");
    assert_eq!(undo_hits[0].1, "push_cow_batch");
    assert_eq!(undo_hits[1].1, "push_meta");

    let dirty_hits = find_raw_wb_dirty_hits(&parsed);
    assert_eq!(dirty_hits.len(), 1, "expected 1 multiline wb.dirty = true hit (ignoring == and false), got {dirty_hits:?}");

    let sheet_mut_hits = find_wb_sheet_mut_hits(&parsed);
    assert_eq!(sheet_mut_hits.len(), 1, "expected 1 multiline wb.sheet_mut( hit, got {sheet_mut_hits:?}");

    let name_hits = find_forbidden_defined_name_hits(&parsed);
    assert_eq!(name_hits.len(), 2, "expected 2 multiline wb.names.push/remove hits, got {name_hits:?}");

    let display_hits = find_bare_value_display_hits(&parsed);
    assert_eq!(display_hits.len(), 3, "expected 3 multiline bare Value::display hits (ignoring Path::display), got {display_hits:?}");

    // G4 collab broadcast raw `.get(r, c)` / `.get_view(r, c)` / `Sheet::get(...)` detection.
    let g4_src = r#"
fn safe_broadcasts(wb: &Workbook, peer: &mut Peer, si: usize, r: u32, c: u32) {
    let blank = Cell::default();
    if let Some(sh) = wb.sheets.get(si) {
        let cell = sh.authored_input(r, c);
        peer.local_set_shared(si, r, c, cell.as_deref().unwrap_or(&blank));
        let st = sh.input_state(r, c);
        peer.local_set(si, r, c, st.input.as_deref().unwrap_or(&blank));
    }
    let literal = Cell { value: Value::Number(1.0), formula: None };
    peer.local_set(si, r, c, &literal);
}

fn bad_inline_and_binding(wb: &Workbook, peer: &mut Peer, si: usize, r: u32, c: u32) {
    let blank = Cell::default();
    let sh = wb.sheet(si);
    let _ = peer.local_set(
        si,
        r,
        c,
        sh
            .get(
                r,
                c,
            )
            .as_deref()
            .unwrap_or(&blank),
    );
    let leaked = sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
    if let Some(p) = Some(peer) {
        let _ = p.local_set_shared(si, r, c, &leaked);
    }
}

fn bad_parent_scope_and_ufcs(sh: &Sheet, peer: &mut Peer, si: usize, r: u32, c: u32) {
    if let Some(raw) = Sheet::get(sh, r, c) {
        let _ = peer.local_set(si, r, c, raw.as_ref());
    }
    let v = sh.get_view(r, c).map(|x| x.to_cell()).unwrap_or_default();
    let _ = peer.local_set(si, r, c, &v);
}

fn allow_comment_vs_string_spoof(sh: &Sheet, peer: &mut Peer, si: usize, r: u32, c: u32) {
    let allowed = sh.get(r, c).unwrap_or_default(); // arch-allow: collab-raw-get
    let _ = peer.local_set(si, r, c, &allowed);
    let _spoof = "arch-allow: collab-raw-get";
    let bad = sh.get(r, c).unwrap_or_default();
    let _ = peer.local_set(si, r, c, &bad);
}

fn closed_sibling_block_not_flagged(sh: &Sheet, peer: &mut Peer, si: usize, r: u32, c: u32, flag: bool) {
    if flag {
        let _display_only = sh.get(r, c);
    }
    let safe = sh.authored_input(r, c).map(|v| v.into_owned()).unwrap_or_default();
    let _ = peer.local_set(si, r, c, &safe);
}

#[cfg(test)]
fn test_only_raw_get(sh: &Sheet, peer: &mut Peer, si: usize, r: u32, c: u32) {
    let raw = sh.get(r, c).unwrap_or_default();
    let _ = peer.local_set(si, r, c, &raw);
}
"#;
    let g4_parsed = parse_production_source(g4_src);
    let (g4_sites, g4_hits) = find_collab_broadcast_raw_get_hits(&g4_parsed);
    assert_eq!(g4_sites, 10, "expected 10 production local_set/local_set_shared sites (excluding #[cfg(test)]), got {g4_sites}");
    assert_eq!(
        g4_hits.len(),
        5,
        "expected 5 G4 violations (multiline inline .get, parent-scope let .get, Sheet::get in if-let header, .get_view, and string-spoofed .get), got {g4_hits:?}"
    );
}

#[test]
fn guard_engine_ignores_comments_strings_and_raw_strings() {
    let src = concat!(
        "// self.wb.sheet_mut(0); self.wb.dirty = true; self.undo.push_meta(x); wb.names.push(x); sh.get_mut(r, c);\n",
        "/* outer block comment\n",
        "   /* nested comment: self.wb.sheet_mut(0); sh.get_mut(1, 2); */\n",
        "   still in outer comment: self.wb.dirty = true; self.undo.push_structure(x); wb.names.remove(0);\n",
        "*/\n",
        "fn literals<'a>(r#type: &'a str) {\n",
        "    let s1 = \"escaped \\\" self.wb.sheet_mut(0); self.wb.dirty = true; wb.names.push(x);\";\n",
        "    let s2 = \"multiline\n",
        "        self.undo.push_chart_edit(x);\n",
        "        sh.get_mut(0, 1);\";\n",
        "    let s3 = r\"wb.sheet_mut(0); wb.dirty = true;\";\n",
        "    let s4 = r#\"self.undo.push_pivot_edit(x); wb.names.remove(0); sh.get_mut(r, c);\"#;\n",
        "    let s5 = r##\"contains r#\"nested\"# and self.wb.sheet_mut(0)\"##;\n",
        "    let b1 = b\"self.wb.dirty = true;\";\n",
        "    let b2 = br#\"self.wb.sheet_mut(0);\"#;\n",
        "    let c1 = c\"wb.names.push(x);\";\n",
        "    let c2 = cr#\"self.undo.push_meta(x);\"#;\n",
        "    let ch = ('{', '}', '\\'', b'{', r#type);\n",
        "    let _ = (s1, s2, s3, s4, s5, b1, b2, c1, c2, ch);\n",
        "    self.wb.dirty = true;\n",
        "}\n",
    );

    let parsed = parse_production_source(src);
    assert!(find_two_arg_sheet_get_mut_hits("crates/app/src/demo.rs", &parsed).is_empty());
    assert!(find_raw_undo_push_hits(&parsed).is_empty());
    assert!(find_forbidden_defined_name_hits(&parsed).is_empty());
    assert!(find_wb_sheet_mut_hits(&parsed).is_empty());

    let dirty_hits = find_raw_wb_dirty_hits(&parsed);
    assert_eq!(dirty_hits.len(), 1, "only the single real production assignment should match");
    assert_eq!(dirty_hits[0].line, 20, "1-based line tracking across multiline comments/strings must stay exact");
}

#[test]
fn guard_engine_strips_cfg_test_and_preserves_adjacent_production_items() {
    let src = r#"
struct NetState {
    pub live_field: usize,
    #[cfg(test)]
    test_map: std::collections::HashMap<String, Vec<u8>>,
    #[cfg(test)]
    pub(crate) border: i32,
}

fn prod_right_after_cfg_test_struct_field(app: &mut SheetApp) {
    let _ = NetState {
        live_field: 1,
        #[cfg(test)]
        test_map: Default::default(),
        #[cfg(test)]
        border: 0
    };
    app.wb.dirty = true;
}

#[cfg(test)]
#[path = "external_tests.rs"]
mod external_tests;

#[cfg(test)]
std::thread_local! {
    static TEST_ONLY: usize = { wb.dirty = true; 0 };
}

fn prod_with_inline_cfg_test(app: &mut SheetApp) {
    #[cfg(test)]
    eprint!("{brace_in_string}");
    #[cfg(test)]
    if let Some(Wrap { inner }) = opt {
        app.wb.sheet_mut(0);
    } else {
        app.wb.dirty = true;
    }
    #[cfg(test)]
    {
        app.undo.push_meta(x);
    }
    #[cfg(not(test))]
    {
        app.wb.sheet_mut(0);
    }
}

#[cfg(all(test, windows))]
fn windows_only_test(app: &mut SheetApp) {
    app.wb.names.push(x);
}

#[test]
#[ignore = "requires fixture"]
fn ignored_unit_test(app: &mut SheetApp) {
    app.wb.names.remove(0);
}
fn prod_immediately_after_test_fn(app: &mut SheetApp) {
    app.wb.names.push(real_violation);
}

#[cfg(test)]
mod inline_tests {
    fn helper(app: &mut SheetApp) {
        app.wb.dirty = true;
        app.wb.sheet_mut(0);
        app.undo.push_structure(x);
    }
}
fn prod_immediately_after_cfg_test_mod(app: &mut SheetApp) {
    app.undo.push_structure(real_bypass);
}
"#;

    let parsed = parse_production_source(src);

    let dirty_hits = find_raw_wb_dirty_hits(&parsed);
    assert_eq!(dirty_hits.len(), 1, "expected only prod_right_after_cfg_test_struct_field: {dirty_hits:?}");
    assert!(parsed.snippet(dirty_hits[0].line).contains("app.wb.dirty = true;"));

    let sheet_mut_hits = find_wb_sheet_mut_hits(&parsed);
    assert_eq!(sheet_mut_hits.len(), 1, "expected only #[cfg(not(test))] production branch: {sheet_mut_hits:?}");

    let name_hits = find_forbidden_defined_name_hits(&parsed);
    assert_eq!(name_hits.len(), 1, "expected only prod_immediately_after_test_fn: {name_hits:?}");
    assert!(parsed.snippet(name_hits[0].line).contains("real_violation"));

    let undo_hits = find_raw_undo_push_hits(&parsed);
    assert_eq!(undo_hits.len(), 1, "expected only prod_immediately_after_cfg_test_mod: {undo_hits:?}");
    assert_eq!(undo_hits[0].1, "push_structure");
    assert!(parsed.snippet(undo_hits[0].0.line).contains("real_bypass"));

    // Same-line production function right after closing `}` of a `#[test]` function must still be caught.
    let same_line = "#[test] fn t() { wb.names.push(a); } fn prod() { wb.names.push(b); }";
    let same_parsed = parse_production_source(same_line);
    let same_hits = find_forbidden_defined_name_hits(&same_parsed);
    assert_eq!(same_hits.len(), 1);

    // Inner `#![cfg(test)]` marks the entire file as test-only.
    let inner_test_file = "#![cfg(test)]\nfn helper() { wb.dirty = true; wb.names.push(a); }";
    let inner_parsed = parse_production_source(inner_test_file);
    assert!(inner_parsed.tokens.is_empty());
}

#[test]
fn guard_engine_ratchet_enforces_caps_exemptions_and_strict_tightening() {
    // 1. Over-cap in listed file must fail with exact file:line, actual, and cap.
    let baseline = &[("crates/app/src/foo.rs", 2)];
    let over_cap = vec![FileHits {
        rel: "crates/app/src/foo.rs".to_owned(),
        entries: vec![
            (10, "wb.dirty = true".to_owned(), "self.wb.dirty = true;".to_owned()),
            (20, "wb.dirty = true".to_owned(), "self.wb.dirty = true;".to_owned()),
            (30, "wb.dirty = true".to_owned(), "self.wb.dirty = true;".to_owned()),
        ],
    }];
    let err = evaluate_ratchet("demo_rule", baseline, &over_cap, false)
        .expect_err("exceeding baseline cap must fail");
    assert!(err.contains("crates/app/src/foo.rs : actual=3 > baseline_cap=2 (+1)"), "{err}");
    assert!(err.contains("crates/app/src/foo.rs:30"), "{err}");

    // 2. Unlisted new file defaults to cap=0 and must fail immediately.
    let new_file = vec![FileHits {
        rel: "crates/app/src/brand_new.rs".to_owned(),
        entries: vec![(7, "wb.sheet_mut(".to_owned(), "self.wb.sheet_mut(0);".to_owned())],
    }];
    let err_new = evaluate_ratchet("demo_rule", baseline, &new_file, false)
        .expect_err("unlisted file with hits must fail with default cap=0");
    assert!(err_new.contains("crates/app/src/brand_new.rs : actual=1 > baseline_cap=0 (+1)"), "{err_new}");
    assert!(err_new.contains("crates/app/src/brand_new.rs:7"), "{err_new}");

    // 3. Under-cap passes in default mode with tightening slack reported, and fails in strict mode.
    let under_cap = vec![FileHits {
        rel: "crates/app/src/foo.rs".to_owned(),
        entries: vec![(10, "wb.dirty = true".to_owned(), "self.wb.dirty = true;".to_owned())],
    }];
    let ok = evaluate_ratchet("demo_rule", baseline, &under_cap, false)
        .expect("reduction below cap should pass default mode");
    assert_eq!(ok.total_actual, 1);
    assert_eq!(ok.total_cap, 2);
    assert_eq!(
        ok.slack,
        vec![RatchetSlack {
            rel: "crates/app/src/foo.rs".to_owned(),
            cap: 2,
            actual: 1,
        }]
    );
    let strict_err = evaluate_ratchet("demo_rule", baseline, &under_cap, true)
        .expect_err("strict ratchet mode must require tightening slack");
    assert!(strict_err.contains("可收紧 -1"), "{strict_err}");

    // 4. Config hygiene: duplicate entries or cap==0 entries must fail.
    assert!(evaluate_ratchet("demo_rule", &[("a.rs", 0)], &[], false).is_err());
    assert!(evaluate_ratchet("demo_rule", &[("a.rs", 1), ("a.rs", 1)], &[], false).is_err());

    // 5. Temporary workbook exemptions vs real live `wb.sheet_mut(` and string-spoofed arch-allow.
    let temp_src = r#"
fn staging_and_exemptions(
    working_wb: &mut Workbook,
    preview_wb: &mut Workbook,
    draft: &mut Workbook,
    snapshot: &mut Workbook,
    copy: &mut Workbook,
    wb: &mut Workbook,
    app: &mut SheetApp,
) {
    working_wb.sheet_mut(0);
    preview_wb.sheet_mut(0);
    draft.sheet_mut(0);
    snapshot.sheet_mut(0);
    copy.sheet_mut(0);
    wb.sheet_mut(0); // arch-allow: temp-workbook
    let _spoof = "arch-allow: temp-workbook"; app.wb.sheet_mut(0);
}
"#;
    let temp_parsed = parse_production_source(temp_src);
    let hits = find_wb_sheet_mut_hits(&temp_parsed);
    assert_eq!(
        hits.len(),
        1,
        "temp identifiers & comment arch-allow must exempt, while string-spoofed arch-allow must NOT exempt: {hits:?}"
    );
    assert!(temp_parsed.snippet(hits[0].line).contains("app.wb.sheet_mut(0)"));
}

#[test]
fn guard_engine_m2_doc_session_and_sheet_app_matchers() {
    let struct_src = r#"
// struct Fake { a: u8 }
pub(crate) struct DemoApp<T: Copy>
where
    T: Default,
{
    pub(crate) wb: HashMap<u64, Vec<(String, Option<usize>)>>,
    #[allow(dead_code)]
    doc: DocState,
    #[cfg(test)]
    test_only_field: bool,
    pub status: String,
    cb: fn(u32, u32) -> Result<bool, String>,
}
"#;
    let parsed_struct = parse_production_source(struct_src);
    let fields = extract_struct_field_names(&parsed_struct, "DemoApp")
        .expect("must parse generic struct with where clause and cfg(test) field");
    assert_eq!(fields, vec!["wb", "doc", "status", "cb"]);

    let impl_src = r#"
// impl SheetApp {}  ParkedDoc
const NOTE: &str = "impl SheetApp {} ParkedDoc";

impl
    SheetApp
{
    fn a(&self) {}
}

impl eframe::App for crate::SheetApp {
    fn update(&mut self) {}
}

impl SomeTrait<SheetApp> for OtherType {
    fn convert(&self) {}
}

impl<T: From<SheetApp>> OtherGeneric<T> {
    fn wrap(&self) {}
}

impl<F: for<'a> Fn(&'a SheetApp)> HrtbOther<F> {
    fn call(&self) {}
}

fn free_helper(_app: &mut SheetApp) {
    let _legacy: ParkedDoc = todo!();
}

#[cfg(test)]
mod tests {
    impl SheetApp {
        fn test_only(&self) {}
    }
    struct ParkedDoc;
}
"#;
    let parsed_impl = parse_production_source(impl_src);
    let impl_hits = find_impl_sheet_app_hits(&parsed_impl);
    assert_eq!(
        impl_hits.len(),
        2,
        "expected only inherent multiline `impl SheetApp` and `impl eframe::App for crate::SheetApp`, got {impl_hits:?}"
    );

    let ident_hits = find_sheet_app_ident_hits(&parsed_impl);
    assert_eq!(
        ident_hits.len(),
        6,
        "expected 6 production `SheetApp` identifiers (excluding comment, string, and #[cfg(test)]), got {ident_hits:?}"
    );

    let parked_hits = find_parked_doc_ident_hits(&parsed_impl);
    assert_eq!(
        parked_hits.len(),
        1,
        "expected 1 production `ParkedDoc` identifier (excluding comment, string, and #[cfg(test)]), got {parked_hits:?}"
    );
}

#[test]
fn guard_engine_m3c_enum_variant_bool_field_extractor() {
    let src = r#"
// enum Msg { Hello { fake_in_comment: bool } }
const NOTE: &str = "enum Msg { Hello { fake_in_str: bool } }";

pub enum Msg {
    Challenge { nonce: u64 },
    Hello {
        site: u32,
        #[serde(default)]
        protocol_gen: u16,
        #[serde(default)]
        min_protocol_gen: u16,
        #[serde(default, rename = "cell_shifts_v2")]
        cell_shifts: bool,
        #[serde(default)]
        binary_v3: bool,
        #[cfg(test)]
        test_only_flag: bool,
        payload: Vec<(u32, bool)>,
    },
    Bye { site: u32 },
}
"#;
    let parsed = parse_production_source(src);
    let fields = extract_enum_variant_fields(&parsed, "Msg", "Hello")
        .expect("must extract fields of Msg::Hello");
    assert_eq!(
        fields,
        vec![
            ("site", Some("u32")),
            ("protocol_gen", Some("u16")),
            ("min_protocol_gen", Some("u16")),
            ("cell_shifts", Some("bool")),
            ("binary_v3", Some("bool")),
            ("payload", None),
        ]
    );
    let bools: Vec<&str> = fields
        .iter()
        .filter_map(|&(name, ty)| (ty == Some("bool")).then_some(name))
        .collect();
    assert_eq!(bools, vec!["cell_shifts", "binary_v3"]);
}

#[test]
fn guard_engine_bare_text_edit_matcher_covers_singleline_multiline_and_ui_shorthands() {
    let src = r##"
// egui::TextEdit::singleline(&mut s) ui.text_edit_singleline(&mut s)
const DOC: &str = "TextEdit::multiline(&mut s) ui.text_edit_multiline(&mut s)";

fn sample_ui(ui: &mut egui::Ui, ctx: &egui::Context, id: egui::Id, buf: &mut String) {
    let _st = egui::TextEdit::load_state(ctx, id);
    egui::TextEdit::store_state(ctx, id, _st.unwrap_or_default());
    let _ok1 = ui_kit::singleline_input(ui, buf, 180.0, "提示");
    let _ok2 = ui_kit::multiline_input(ui, buf, 220.0, 3, "多行");

    let _bad1 = ui.add(egui::TextEdit::singleline(buf));
    let _bad2 = ui.add(
        egui::TextEdit
            ::multiline(buf)
    );
    let _bad3 = ui.add(TextEdit::singleline(buf));
    let _bad4 = ui.text_edit_singleline(buf);
    let _bad5 = ui
        .text_edit_multiline(buf);
}

#[cfg(test)]
fn test_only(ui: &mut egui::Ui, buf: &mut String) {
    let _ = ui.add(egui::TextEdit::singleline(buf));
    let _ = ui.text_edit_singleline(buf);
}
"##;
    let parsed = parse_production_source(src);
    let hits = find_bare_text_edit_hits(&parsed);
    let details: Vec<&str> = hits.iter().map(|h| h.detail.as_str()).collect();
    assert_eq!(
        details,
        vec![
            "TextEdit::singleline",
            "TextEdit::multiline",
            "TextEdit::singleline",
            ".text_edit_singleline(",
            ".text_edit_multiline(",
        ],
        "unexpected bare TextEdit hits: {hits:?}"
    );
}

#[test]
fn guard_engine_legacy_focus_and_sidebar_matcher_detects_bypass_and_ignores_tests() {
    let src = r##"
// self.interaction.tb_sel = Some(0); self.pivot_ui.sidebar_open = true;
const NOTE: &str = "chart_sel: None, comments_panel.open";

struct Clean {
    canvas_focus: CanvasFocusSlot,
    non_ai_sidebar: NonAiSidebarSlot,
}

fn allowed_local(app: &SheetApp) {
    let chart_sel: Option<usize> = app.interaction.selected_chart();
    let _ = chart_sel;
}

struct Bad {
    tb_sel: Option<usize>,
    sidebar_open: bool,
}

fn bad_accesses(app: &mut SheetApp) {
    app.interaction
        .chart_sel = Some(0);
    app.interaction.pic_sel = None;
    app.comments_panel.open = true;
    app.app.version_history.open = false;
    app.app.tree_open = true;
}

#[cfg(test)]
mod tests {
    struct TestOnly {
        tb_sel: Option<usize>,
        sidebar_open: bool,
    }
    fn ignore_in_test(t: &mut TestOnly) {
        t.tb_sel = Some(1);
        t.sidebar_open = true;
    }
}
"##;
    let parsed = parse_production_source(src);
    let hits = find_legacy_focus_and_sidebar_hits(&parsed);
    let details: Vec<&str> = hits.iter().map(|h| h.detail.as_str()).collect();
    assert_eq!(
        details,
        vec![
            "tb_sel:",
            "sidebar_open:",
            ".chart_sel",
            ".pic_sel",
            "comments_panel.open",
            "version_history.open",
            ".tree_open",
        ],
        "unexpected legacy focus/sidebar hits: {hits:?}"
    );
}

#[test]
fn m6_base_dynamic_merge_base_and_non_git_fallback() {
    let root = repo_root();
    let expected_root_base = if root.join(".git").exists() {
        let probe = |args: &[&str]| -> Option<String> {
            let out = std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let sha = String::from_utf8(out.stdout).ok()?.trim().to_owned();
            (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
        };
        probe(&["merge-base", "HEAD", "origin/main"])
            .or_else(|| probe(&["rev-parse", "--verify", "HEAD^"]))
    } else {
        None
    };

    let resolved = m6_base_git_fallback(&root);
    assert_eq!(
        resolved, expected_root_base,
        "m6_base_git_fallback must match dynamic merge-base/HEAD^ when Git history exists, or None in standalone/shallow copies"
    );
    if let Some(ref sha) = resolved {
        assert_eq!(sha.len(), 40);
        assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
    } else if !root.join(".git").exists() {
        assert_eq!(
            m6_base_with_override(&root, None),
            Ok(None),
            "standalone non-Git source copy must cleanly fall back to None when CELLAN_ARCH_DIFF_BASE is unset"
        );
        assert_eq!(
            m6_incremental_admission_for_root(&root, None),
            Ok(false),
            "standalone non-Git incremental admission must succeed cleanly via fallback"
        );
    }

    // Explicitly configured invalid CELLAN_ARCH_DIFF_BASE must fail closed in both Git and standalone copies.
    let bad_hex = "z".repeat(40);
    for bad in ["", "HEAD^", "not-a-commit", bad_hex.as_str()] {
        assert!(
            m6_base_with_override(&root, Some(bad)).is_err(),
            "invalid explicit CELLAN_ARCH_DIFF_BASE `{bad}` must fail"
        );
        assert!(
            m6_incremental_admission_for_root(&root, Some(bad)).is_err(),
            "incremental admission must reject invalid explicit CELLAN_ARCH_DIFF_BASE `{bad}`"
        );
    }

    // Outside any Git repository: must gracefully return None, while explicit commit IDs fail closed.
    let env = crate::test_env::TestEnv::new("m6-base-dynamic-fallback");
    let non_git = env.path("standalone-src");
    fs::create_dir_all(&non_git).expect("create non-git dir");
    assert_eq!(
        m6_base_git_fallback(&non_git),
        None,
        "non-git source archive directory must yield None"
    );
    assert_eq!(
        m6_incremental_admission_for_root(&non_git, None),
        Ok(false),
        "non-git source archive directory without explicit base must skip cleanly"
    );
    assert!(
        m6_incremental_admission_for_root(&non_git, Some(&"0".repeat(40))).is_err(),
        "non-git directory with explicit CELLAN_ARCH_DIFF_BASE must fail closed"
    );

    // Git repo without origin/main: single commit yields None; 2 commits falls back to HEAD^;
    // adding origin/main prefers merge-base over HEAD^; nested non-git subdir still yields None.
    let git_dir = env.path("local-repo");
    fs::create_dir_all(&git_dir).expect("create git dir");
    let ceiling = env.root().to_path_buf();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&git_dir)
            .env("GIT_CEILING_DIRECTORIES", &ceiling)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@cellan.local"]);
    run_git(&["config", "user.name", "CELLAN Test"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    fs::write(git_dir.join("a.txt"), "v1\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "c1"]);
    let c1 = run_git(&["rev-parse", "HEAD"]);
    assert_eq!(
        m6_base_git_fallback(&git_dir),
        None,
        "single-commit repo without origin/main or HEAD^ must return None"
    );
    fs::write(git_dir.join("a.txt"), "v2\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "c2"]);
    assert_eq!(
        m6_base_git_fallback(&git_dir).as_deref(),
        Some(c1.as_str()),
        "repo without origin/main must fall back dynamically to HEAD^"
    );
    let nested_non_git = git_dir.join("standalone-sub");
    fs::create_dir_all(&nested_non_git).expect("create nested non-git dir");
    assert_eq!(
        m6_base_git_fallback(&nested_non_git),
        None,
        "non-git copy nested under a parent Git repo must still yield None"
    );
    run_git(&["update-ref", "refs/remotes/origin/main", &c1]);
    fs::write(git_dir.join("a.txt"), "v3\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "c3"]);
    assert_eq!(
        m6_base_git_fallback(&git_dir).as_deref(),
        Some(c1.as_str()),
        "repo with origin/main must dynamically resolve merge-base HEAD origin/main over HEAD^"
    );
}

#[test]
fn app_struct_size_of_ratchets() {
    use std::mem::size_of;

    // Measured after boxing large inline sub-states (#38):
    //   SheetApp:         73,656 B -> 6,664 B (11.1x smaller; constructors return Box<SheetApp>)
    //   DocSession:       14,024 B -> 2,704 B (5.2x smaller; parked tabs swap in place)
    //   DocCore:           5,296 B -> 2,672 B
    //   DocState:          8,704 B -> 6,272 B (rejoin_style_baseline & compare boxed)
    //   DialogsState:     13,264 B -> 5,240 B (data, pagination_cache, chart_edit boxed)
    //   PrintStudioState:    872 B ->   472 B (hf_draft boxed)
    //   PageBreaks:        3,160 B -> 1,432 B (print_preview boxed)
    let checks: &[(&str, usize, usize)] = &[
        ("SheetApp", size_of::<crate::SheetApp>(), 8_192),
        ("DocSession", size_of::<crate::doc_session::DocSession>(), 3_584),
        ("DocCore", size_of::<crate::doc_session::DocCore>(), 3_584),
        ("DocState", size_of::<crate::doc_session::DocState>(), 7_168),
        ("DialogsState", size_of::<crate::app_state::DialogsState>(), 6_144),
        ("PrintStudioState", size_of::<crate::print_studio::PrintStudioState>(), 640),
        ("PageBreaks", size_of::<crate::grid_render_cache::PageBreaks>(), 1_792),
        ("TabSlot", size_of::<crate::doc_session::TabSlot>(), 24),
    ];
    for &(name, actual, cap) in checks {
        assert!(
            actual <= cap,
            "stack-safety size_of ratchet breached for {name}: actual {actual} B > cap {cap} B \
             (Box large inline fields instead of growing stack-copied app structs)"
        );
    }
    assert_eq!(
        size_of::<Box<crate::SheetApp>>(),
        size_of::<usize>(),
        "Box<SheetApp> must stay a single pointer on the stack"
    );
}

#[test]
fn all_core_integration_test_files_are_registered_in_cargo_or_hubs() {
    let root = repo_root();
    let cargo_toml = fs::read_to_string(root.join("crates/core/Cargo.toml"))
        .expect("read crates/core/Cargo.toml");
    assert!(
        cargo_toml.contains("autotests = false"),
        "crates/core/Cargo.toml must set `autotests = false` so integration tests stay consolidated"
    );

    let mut registered: HashSet<String> = HashSet::new();
    let mut hub_files: Vec<String> = Vec::new();
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("path = \"tests/")
            && let Some(file) = rest.strip_suffix('"')
        {
            registered.insert(file.to_owned());
            if file.starts_with("core_") {
                hub_files.push(file.to_owned());
            }
        }
    }
    assert!(
        !hub_files.is_empty(),
        "expected consolidated `core_*.rs` hub targets in crates/core/Cargo.toml"
    );

    let tests_dir = root.join("crates/core/tests");
    for hub in &hub_files {
        let src = fs::read_to_string(tests_dir.join(hub))
            .unwrap_or_else(|e| panic!("read hub {hub}: {e}"));
        for line in src.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("#[path = \"")
                && let Some(file) = rest.strip_suffix("\"]")
            {
                assert!(
                    registered.insert(file.to_owned()),
                    "duplicate registration of crates/core/tests/{file} across hubs/Cargo.toml"
                );
            }
        }
    }

    let mut orphans = Vec::new();
    for entry in fs::read_dir(&tests_dir).expect("read crates/core/tests") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !registered.contains(&name) {
                orphans.push(name);
            }
        }
    }
    orphans.sort();
    assert!(
        orphans.is_empty(),
        "crates/core/tests/*.rs contains unregistered test files (add to an appropriate core_*.rs hub or Cargo.toml [[test]]): {orphans:?}"
    );
}
