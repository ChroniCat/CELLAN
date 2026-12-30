//! 流式安全轻量级 Markdown 解析与渲染器（专供 AI 表格助手开放式阅读流）。
//!
//! 支持：
//! - 标题（`#` / `##` / `###`，严格要求 `#` 后带空白，避免把 `#REF!` / `#DIV/0!` 误判为标题）
//! - 行内富文本（`**粗体**`、`*斜体*`、`~~删除线~~`、`` `公式/代码徽章` ``、`[链接](url)`）
//! - 无序列表（`- ` / `* ` / `+ `）与有序列表（`1. `）悬挂缩进
//! - 围栏代码块（`` ``` `` / `~~~`），带语言标签与一键「复制」反馈，支持流式未闭合代码块
//! - Markdown 表格（`| a | b |` + 对齐分隔行），全宽自适应无横向撑宽
//! - 引用块（`> `）与水平分隔线（`---`）
//! - 全量走 `crate::theme::palette()`（浅色/护眼/深色/高对比），全整数逻辑字号（11/12/13/14/16）

use crate::theme::ThemePalette;
use crate::ui_kit;
use eframe::egui::{
    self, Align2, Color32, FontFamily, FontId, Rect, Sense, Stroke, TextFormat, Vec2,
    text::LayoutJob,
};
use std::collections::HashMap;

#[cfg(test)]
std::thread_local! {
    static TEST_PARSE_BLOCKS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_PARSED_BLOCKS_TOTAL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_PARSE_INLINES_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_LAYOUT_JOB_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_GALLEY_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TestPerfCounters {
    pub(crate) parse_blocks_calls: usize,
    pub(crate) parsed_blocks_total: usize,
    pub(crate) parse_inlines_calls: usize,
    pub(crate) layout_job_builds: usize,
}

#[cfg(test)]
pub(crate) fn reset_test_perf_counters() {
    TEST_PARSE_BLOCKS_CALLS.with(|c| c.set(0));
    TEST_PARSED_BLOCKS_TOTAL.with(|c| c.set(0));
    TEST_PARSE_INLINES_CALLS.with(|c| c.set(0));
    TEST_LAYOUT_JOB_BUILDS.with(|c| c.set(0));
    TEST_GALLEY_BUILDS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn read_test_perf_counters() -> TestPerfCounters {
    TestPerfCounters {
        parse_blocks_calls: TEST_PARSE_BLOCKS_CALLS.with(std::cell::Cell::get),
        parsed_blocks_total: TEST_PARSED_BLOCKS_TOTAL.with(std::cell::Cell::get),
        parse_inlines_calls: TEST_PARSE_INLINES_CALLS.with(std::cell::Cell::get),
        layout_job_builds: TEST_LAYOUT_JOB_BUILDS.with(std::cell::Cell::get),
    }
}

#[cfg(test)]
pub(crate) fn read_test_galley_builds() -> usize {
    TEST_GALLEY_BUILDS.with(std::cell::Cell::get)
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn reset_test_galley_builds() {
    TEST_GALLEY_BUILDS.with(|c| c.set(0));
}

#[inline]
fn record_layout_job_build() {
    #[cfg(test)]
    TEST_LAYOUT_JOB_BUILDS.with(|c| c.set(c.get() + 1));
}

#[inline]
fn record_galley_build() {
    #[cfg(test)]
    TEST_GALLEY_BUILDS.with(|c| c.set(c.get() + 1));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MdBlock {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(String),
    CodeBlock {
        lang: String,
        code: String,
        closed: bool,
    },
    BulletList(Vec<String>),
    OrderedList(Vec<(String, String)>),
    Blockquote(Vec<String>),
    Table {
        headers: Vec<String>,
        alignments: Vec<TableAlign>,
        rows: Vec<Vec<String>>,
    },
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InlineSpan {
    Text(String),
    Bold(String),
    Italic(String),
    Strike(String),
    Code(String),
    Link { label: String, url: String },
}

struct LineSpan<'a> {
    text: &'a str,
    end_byte: usize,
    complete: bool,
}

fn split_lines_with_spans(input: &str) -> Vec<LineSpan<'_>> {
    let bytes = input.as_bytes();
    let mut lines = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if let Some(rel) = input[pos..].find('\n') {
            let nl = pos + rel;
            let text_end = if nl > pos && bytes[nl - 1] == b'\r' {
                nl - 1
            } else {
                nl
            };
            lines.push(LineSpan {
                text: &input[pos..text_end],
                end_byte: nl + 1,
                complete: true,
            });
            pos = nl + 1;
        } else {
            lines.push(LineSpan {
                text: &input[pos..],
                end_byte: bytes.len(),
                complete: false,
            });
            break;
        }
    }
    lines
}

#[derive(Clone, Debug)]
enum OpenTailCursor {
    /// Trailing unclosed fenced code block (`tail.len() == 1`, opening fence line complete).
    CodeBlock {
        fence_ch: char,
        fence_len: usize,
        /// Byte offset inside the parsed slice (or `cached_text`) where the current
        /// (possibly incomplete) trailing code line starts.
        line_start_byte: usize,
        /// Byte length of `MdBlock::CodeBlock.code` covering all complete lines before
        /// `line_start_byte`.
        committed_code_len: usize,
        /// Number of complete lines folded into `code[..committed_code_len]`.
        committed_lines: usize,
    },
    /// Trailing open table (`tail.len() == 1`, separator line complete).
    Table {
        col_count: usize,
        /// Byte offset inside the parsed slice (or `cached_text`) where the current
        /// (possibly incomplete) trailing row line starts.
        line_start_byte: usize,
        /// Number of complete rows strictly before `line_start_byte`.
        committed_rows: usize,
    },
}

impl OpenTailCursor {
    fn offset_by(self, base_byte: usize) -> Self {
        match self {
            Self::CodeBlock {
                fence_ch,
                fence_len,
                line_start_byte,
                committed_code_len,
                committed_lines,
            } => Self::CodeBlock {
                fence_ch,
                fence_len,
                line_start_byte: base_byte + line_start_byte,
                committed_code_len,
                committed_lines,
            },
            Self::Table {
                col_count,
                line_start_byte,
                committed_rows,
            } => Self::Table {
                col_count,
                line_start_byte: base_byte + line_start_byte,
                committed_rows,
            },
        }
    }
}

struct SpannedBlock {
    block: MdBlock,
    /// `input` 内消费完该块最后一行（含行尾换行符）后的字节偏移。
    end_byte: usize,
    /// 在仅向 `input` 尾部追加字节的流式场景下，该块及其与后续文本的边界是否已完全冻结。
    finalized: bool,
    /// When this block is the trailing unclosed code block or open table at EOF,
    /// records the byte cursor needed for O(delta) incremental line-append updates (F46).
    open_tail: Option<OpenTailCursor>,
}

fn parse_blocks_spanned(input: &str) -> Vec<SpannedBlock> {
    #[cfg(test)]
    TEST_PARSE_BLOCKS_CALLS.with(|c| c.set(c.get() + 1));

    let lines = split_lines_with_spans(input);
    let num_complete_lines = lines
        .last()
        .map_or(0, |l| if l.complete { lines.len() } else { lines.len() - 1 });
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let raw = lines[i].text;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // 1. 围栏代码块（``` 或 ~~~）
        if let Some((fence_ch, fence_len, lang)) = parse_fence_open(trimmed) {
            let open_idx = i;
            i += 1;
            let mut code_lines = Vec::new();
            let mut closed = false;
            while i < lines.len() {
                if is_fence_close(lines[i].text.trim(), fence_ch, fence_len) {
                    closed = true;
                    i += 1;
                    break;
                }
                code_lines.push(lines[i].text);
                i += 1;
            }
            let end_byte = lines[i - 1].end_byte;
            let finalized = closed && i <= num_complete_lines;
            let code = code_lines.join("\n");
            let open_tail = if !closed && i == lines.len() && lines[open_idx].complete {
                let total_code_lines = i - open_idx - 1;
                let (line_start_byte, committed_lines, committed_code_len) =
                    if total_code_lines > 0 && !lines[i - 1].complete {
                        let committed = total_code_lines - 1;
                        let committed_len = if committed == 0 {
                            0
                        } else {
                            code.len() - lines[i - 1].text.len() - 1
                        };
                        (lines[i - 2].end_byte, committed, committed_len)
                    } else {
                        (lines[i - 1].end_byte, total_code_lines, code.len())
                    };
                Some(OpenTailCursor::CodeBlock {
                    fence_ch,
                    fence_len,
                    line_start_byte,
                    committed_code_len,
                    committed_lines,
                })
            } else {
                None
            };
            blocks.push(SpannedBlock {
                block: MdBlock::CodeBlock {
                    lang: lang.to_owned(),
                    code,
                    closed,
                },
                end_byte,
                finalized,
                open_tail,
            });
            continue;
        }

        // 2. 水平分隔线（--- / *** / ___）
        if is_horizontal_rule(trimmed) {
            let end_byte = lines[i].end_byte;
            i += 1;
            blocks.push(SpannedBlock {
                block: MdBlock::Rule,
                end_byte,
                finalized: i <= num_complete_lines,
                open_tail: None,
            });
            continue;
        }

        // 3. ATX 标题（# / ## / ###；必须后跟空格，避免误伤 #REF! / #N/A）
        if let Some((level, text)) = parse_heading(trimmed) {
            let end_byte = lines[i].end_byte;
            i += 1;
            blocks.push(SpannedBlock {
                block: MdBlock::Heading {
                    level,
                    text: text.to_owned(),
                },
                end_byte,
                finalized: i <= num_complete_lines,
                open_tail: None,
            });
            continue;
        }

        // 4. Markdown 表格（当前行含 `|` 且下一行为合法分隔行）
        if i + 1 < lines.len()
            && raw.contains('|')
            && let Some(alignments) = parse_table_separator(lines[i + 1].text)
        {
            let sep_idx = i + 1;
            let mut headers = split_table_row(raw);
            let col_count = headers.len().max(alignments.len()).max(1);
            headers.resize(col_count, String::new());
            let mut aligns = alignments;
            aligns.resize(col_count, TableAlign::Left);
            i += 2;
            let first_row_idx = i;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_trim = lines[i].text.trim();
                if row_trim.is_empty()
                    || !lines[i].text.contains('|')
                    || parse_fence_open(row_trim).is_some()
                    || parse_heading(row_trim).is_some()
                {
                    break;
                }
                let mut cells = split_table_row(lines[i].text);
                cells.resize(col_count, String::new());
                cells.truncate(col_count);
                rows.push(cells);
                i += 1;
            }
            let end_byte = lines[i - 1].end_byte;
            let finalized = i < lines.len() && (i + 1) <= num_complete_lines;
            let open_tail = if i == lines.len() && lines[sep_idx].complete {
                let (line_start_byte, committed_rows) =
                    if i > first_row_idx && !lines[i - 1].complete {
                        (lines[i - 2].end_byte, rows.len() - 1)
                    } else {
                        (lines[i - 1].end_byte, rows.len())
                    };
                Some(OpenTailCursor::Table {
                    col_count,
                    line_start_byte,
                    committed_rows,
                })
            } else {
                None
            };
            blocks.push(SpannedBlock {
                block: MdBlock::Table {
                    headers,
                    alignments: aligns,
                    rows,
                },
                end_byte,
                finalized,
                open_tail,
            });
            continue;
        }

        // 5. 引用块（> ...）
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let qt = lines[i].text.trim();
                if let Some(rest) = qt.strip_prefix('>') {
                    quote_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
                    i += 1;
                } else {
                    break;
                }
            }
            let end_byte = lines[i - 1].end_byte;
            let finalized = i < lines.len() && (i + 1) <= num_complete_lines;
            blocks.push(SpannedBlock {
                block: MdBlock::Blockquote(quote_lines),
                end_byte,
                finalized,
                open_tail: None,
            });
            continue;
        }

        // 6. 无序列表（- / * / + / •）
        if parse_bullet_item(raw).is_some() {
            let mut items: Vec<String> = Vec::new();
            while i < lines.len() {
                let cur = lines[i].text;
                if let Some(item_text) = parse_bullet_item(cur) {
                    items.push(item_text.to_owned());
                    i += 1;
                } else if (cur.starts_with("  ") || cur.starts_with('\t'))
                    && !cur.trim().is_empty()
                    && !items.is_empty()
                    && parse_ordered_item(cur).is_none()
                    && parse_fence_open(cur.trim()).is_none()
                {
                    if let Some(last) = items.last_mut() {
                        last.push('\n');
                        last.push_str(cur.trim());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            let end_byte = lines[i - 1].end_byte;
            let finalized = i < lines.len() && (i + 1) <= num_complete_lines;
            blocks.push(SpannedBlock {
                block: MdBlock::BulletList(items),
                end_byte,
                finalized,
                open_tail: None,
            });
            continue;
        }

        // 7. 有序列表（1. / 2.）
        if parse_ordered_item(raw).is_some() {
            let mut items: Vec<(String, String)> = Vec::new();
            while i < lines.len() {
                let cur = lines[i].text;
                if let Some((num, item_text)) = parse_ordered_item(cur) {
                    items.push((num, item_text.to_owned()));
                    i += 1;
                } else if (cur.starts_with("  ") || cur.starts_with('\t'))
                    && !cur.trim().is_empty()
                    && !items.is_empty()
                    && parse_bullet_item(cur).is_none()
                    && parse_fence_open(cur.trim()).is_none()
                {
                    if let Some((_, last)) = items.last_mut() {
                        last.push('\n');
                        last.push_str(cur.trim());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            let end_byte = lines[i - 1].end_byte;
            let finalized = i < lines.len() && (i + 1) <= num_complete_lines;
            blocks.push(SpannedBlock {
                block: MdBlock::OrderedList(items),
                end_byte,
                finalized,
                open_tail: None,
            });
            continue;
        }

        // 8. 普通段落（保留单换行，贴合中文大模型分段习惯）
        let mut para_lines = vec![raw.trim_end()];
        i += 1;
        let mut broke_on_table = false;
        while i < lines.len() {
            let next = lines[i].text;
            let nt = next.trim();
            if nt.is_empty()
                || parse_fence_open(nt).is_some()
                || is_horizontal_rule(nt)
                || parse_heading(nt).is_some()
                || nt.starts_with('>')
                || parse_bullet_item(next).is_some()
                || parse_ordered_item(next).is_some()
            {
                break;
            }
            if i + 1 < lines.len()
                && next.contains('|')
                && parse_table_separator(lines[i + 1].text).is_some()
            {
                broke_on_table = true;
                break;
            }
            para_lines.push(next.trim_end());
            i += 1;
        }
        let end_byte = lines[i - 1].end_byte;
        let lookahead_end = if broke_on_table { i + 2 } else { i + 1 };
        let finalized = i < lines.len() && lookahead_end <= num_complete_lines;
        blocks.push(SpannedBlock {
            block: MdBlock::Paragraph(para_lines.join("\n")),
            end_byte,
            finalized,
            open_tail: None,
        });
    }

    #[cfg(test)]
    TEST_PARSED_BLOCKS_TOTAL.with(|c| c.set(c.get() + blocks.len()));

    blocks
}

/// 将任意（含流式未闭合）Markdown 文本解析为块级 AST；永不 panic。
pub(crate) fn parse_blocks(input: &str) -> Vec<MdBlock> {
    parse_blocks_spanned(input)
        .into_iter()
        .map(|sb| sb.block)
        .collect()
}

fn parse_fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let rest = trimmed[count..].trim();
    // 行内反引号如 ```foo``` 不应被当成围栏块
    if first == '`' && rest.contains('`') {
        return None;
    }
    Some((first, count, rest))
}

fn is_fence_close(trimmed: &str, ch: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch == ' ' || ch == '\t' {
            continue;
        }
        if !matches!(ch, '-' | '*' | '_') {
            return false;
        }
        if let Some(m) = marker {
            if m != ch {
                return false;
            }
        } else {
            marker = Some(ch);
        }
        count += 1;
    }
    count >= 3
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let after = &trimmed[hashes..];
    if !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let body = after.trim().trim_end_matches('#').trim_end();
    if body.is_empty() {
        return None;
    }
    Some((hashes.min(3) as u8, body))
}

fn parse_bullet_item(raw: &str) -> Option<&str> {
    let trimmed = raw.trim_start();
    if raw.len() - trimmed.len() > 4 {
        return None;
    }
    for prefix in ["- ", "* ", "+ ", "• "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(rest.trim_end());
        }
    }
    None
}

fn parse_ordered_item(raw: &str) -> Option<(String, &str)> {
    let trimmed = raw.trim_start();
    if raw.len() - trimmed.len() > 4 {
        return None;
    }
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let rest = &trimmed[digits..];
    let after = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))?;
    Some((format!("{}.", &trimmed[..digits]), after.trim_end()))
}

fn split_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(stripped) = s.strip_prefix('|') {
        s = stripped;
    }
    if let Some(stripped) = s.strip_suffix('|') {
        s = stripped;
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '`' => {
                in_code = !in_code;
                cur.push(ch);
            }
            '|' if !in_code => {
                cells.push(cur.trim().to_owned());
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    cells.push(cur.trim().to_owned());
    cells
}

fn parse_table_separator(line: &str) -> Option<Vec<TableAlign>> {
    if !line.contains('-') || !line.contains('|') {
        return None;
    }
    let cells = split_table_row(line);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in cells {
        let c = cell.trim();
        if c.is_empty() {
            return None;
        }
        let left = c.starts_with(':');
        let right = c.ends_with(':');
        let core = c.trim_start_matches(':').trim_end_matches(':');
        if core.is_empty() || !core.bytes().all(|b| b == b'-') {
            return None;
        }
        aligns.push(match (left, right) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        });
    }
    Some(aligns)
}

/// 解析单行/段落内的行内 Markdown 语法；未闭合标记安全降级为普通文本。
pub(crate) fn parse_inlines(text: &str) -> Vec<InlineSpan> {
    #[cfg(test)]
    TEST_PARSE_INLINES_CALLS.with(|c| c.set(c.get() + 1));

    let mut out = Vec::new();
    let mut plain = String::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    let flush_plain = |plain: &mut String, out: &mut Vec<InlineSpan>| {
        if !plain.is_empty() {
            out.push(InlineSpan::Text(std::mem::take(plain)));
        }
    };

    while i < bytes.len() {
        // 1. 行内代码 `...`
        if bytes[i] == b'`' {
            let tick_count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let content_start = i + tick_count;
            if let Some(rel_end) = find_closing_ticks(&text[content_start..], tick_count) {
                let code = &text[content_start..content_start + rel_end];
                if !code.is_empty() {
                    flush_plain(&mut plain, &mut out);
                    out.push(InlineSpan::Code(code.trim().to_owned()));
                    i = content_start + rel_end + tick_count;
                    continue;
                }
            }
            // 未闭合（如流式输出中）：原样输出，避免文字闪烁消失
            plain.push_str(&text[i..content_start]);
            i = content_start;
            continue;
        }

        // 2. 粗体 **...**
        if bytes[i..].starts_with(b"**") {
            let content_start = i + 2;
            if content_start < bytes.len()
                && !text[content_start..].starts_with(char::is_whitespace)
                && let Some(rel_end) = find_closing_double(&text[content_start..], "**")
            {
                let inner = &text[content_start..content_start + rel_end];
                if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                    flush_plain(&mut plain, &mut out);
                    out.push(InlineSpan::Bold(inner.to_owned()));
                    i = content_start + rel_end + 2;
                    continue;
                }
            }
            plain.push_str("**");
            i += 2;
            continue;
        }

        // 3. 删除线 ~~...~~
        if bytes[i..].starts_with(b"~~") {
            let content_start = i + 2;
            if content_start < bytes.len()
                && !text[content_start..].starts_with(char::is_whitespace)
                && let Some(rel_end) = find_closing_double(&text[content_start..], "~~")
            {
                let inner = &text[content_start..content_start + rel_end];
                if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                    flush_plain(&mut plain, &mut out);
                    out.push(InlineSpan::Strike(inner.to_owned()));
                    i = content_start + rel_end + 2;
                    continue;
                }
            }
            plain.push_str("~~");
            i += 2;
            continue;
        }

        // 4. 斜体 *...*（避免误伤数学/公式乘法如 B2*C2*1.13）
        if bytes[i] == b'*' && !bytes[i..].starts_with(b"**") {
            let prev_alnum = text[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            let content_start = i + 1;
            let next_alnum = text[content_start..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            if !(prev_alnum && next_alnum)
                && content_start < bytes.len()
                && !text[content_start..].starts_with(char::is_whitespace)
                && let Some(rel_end) = find_closing_single_star(&text[content_start..])
            {
                let inner = &text[content_start..content_start + rel_end];
                if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                    flush_plain(&mut plain, &mut out);
                    out.push(InlineSpan::Italic(inner.to_owned()));
                    i = content_start + rel_end + 1;
                    continue;
                }
            }
            plain.push('*');
            i += 1;
            continue;
        }

        // 5. 链接 [label](url)
        if bytes[i] == b'[' {
            if let Some((label, url, total_len)) = parse_inline_link(&text[i..]) {
                flush_plain(&mut plain, &mut out);
                out.push(InlineSpan::Link {
                    label: label.to_owned(),
                    url: url.to_owned(),
                });
                i += total_len;
                continue;
            }
            plain.push('[');
            i += 1;
            continue;
        }

        // 6. 反斜杠转义常见 Markdown 标点
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next_b = bytes[i + 1];
            if matches!(next_b, b'*' | b'`' | b'_' | b'[' | b']' | b'\\' | b'~') {
                plain.push(next_b as char);
                i += 2;
                continue;
            }
        }

        let ch = text[i..].chars().next().unwrap();
        plain.push(ch);
        i += ch.len_utf8();
    }

    flush_plain(&mut plain, &mut out);
    out
}

fn find_closing_ticks(s: &str, count: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == count {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn find_closing_double(s: &str, delim: &str) -> Option<usize> {
    let db = delim.as_bytes();
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_code = false;
    while i + 1 < bytes.len() {
        if bytes[i] == b'`' {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if !in_code && &bytes[i..i + 2] == db {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_closing_single_star(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_code = false;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if !in_code && bytes[i] == b'*' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                i += 2;
                continue;
            }
            if i > 0 && bytes[i - 1] == b'\\' {
                i += 1;
                continue;
            }
            return Some(i);
        }
        if bytes[i] == b'\n' {
            return None;
        }
        i += 1;
    }
    None
}

fn parse_inline_link(s: &str) -> Option<(&str, &str, usize)> {
    let rest = s.strip_prefix('[')?;
    let close_bracket = rest.find(']')?;
    let label = &rest[..close_bracket];
    if label.is_empty() || label.contains('\n') {
        return None;
    }
    let after = &rest[close_bracket + 1..];
    let url_part = after.strip_prefix('(')?;
    let close_paren = url_part.find(')')?;
    let url = url_part[..close_paren].trim();
    if url.is_empty() || url.contains('\n') || url.contains(' ') {
        return None;
    }
    let total = 1 + close_bracket + 1 + 1 + close_paren + 1;
    Some((label, url, total))
}

fn line_height_for(size: f32) -> f32 {
    if size >= 16.0 {
        24.0
    } else if size >= 14.0 {
        21.0
    } else if size >= 13.0 {
        20.0
    } else {
        18.0
    }
}

fn is_safe_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.chars().any(char::is_control) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    !rest.is_empty() && !rest.starts_with('/')
}

#[cfg(test)]
fn strip_inline_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for span in parse_inlines(text) {
        match span {
            InlineSpan::Text(t)
            | InlineSpan::Bold(t)
            | InlineSpan::Italic(t)
            | InlineSpan::Strike(t)
            | InlineSpan::Code(t)
            | InlineSpan::Link { label: t, .. } => out.push_str(&t),
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn table_to_tsv(headers: &[String], rows: &[Vec<String>]) -> String {
    let clean_cell = |s: &str| -> String {
        strip_inline_markdown(s)
            .replace(['\t', '\r', '\n'], " ")
            .trim()
            .to_owned()
    };
    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(
        headers
            .iter()
            .map(|h| clean_cell(h))
            .collect::<Vec<_>>()
            .join("\t"),
    );
    for row in rows {
        lines.push(
            row.iter()
                .map(|c| clean_cell(c))
                .collect::<Vec<_>>()
                .join("\t"),
        );
    }
    lines.join("\n")
}

fn build_inline_job_with_links(
    ctx: &egui::Context,
    text: &str,
    size: f32,
    base_color: Color32,
    pal: ThemePalette,
    max_width: f32,
    base_bold: bool,
) -> (LayoutJob, Vec<(usize, usize, String)>) {
    record_layout_job_build();
    let mut job = LayoutJob::default();
    job.wrap.max_width = max_width.max(40.0);

    let lh = Some(line_height_for(size));
    let normal_font = if base_bold {
        ui_kit::medium_in(ctx, size)
    } else {
        FontId::proportional(size)
    };
    let normal_fmt = TextFormat {
        font_id: normal_font,
        color: base_color,
        line_height: lh,
        ..Default::default()
    };
    let bold_fmt = TextFormat {
        font_id: if base_bold {
            ui_kit::ui_bold_in(ctx, size)
        } else {
            ui_kit::medium_in(ctx, size)
        },
        color: pal.text,
        line_height: lh,
        ..Default::default()
    };
    let italic_fmt = match ui_kit::ui_italic_in(ctx, size) {
        Some(fid) => TextFormat {
            font_id: fid,
            color: base_color,
            line_height: lh,
            ..Default::default()
        },
        None => TextFormat {
            font_id: FontId::proportional(size),
            color: base_color,
            italics: true,
            line_height: lh,
            ..Default::default()
        },
    };
    let strike_fmt = TextFormat {
        font_id: FontId::proportional(size),
        color: pal.text_weak,
        strikethrough: Stroke::new(1.0_f32, pal.text_weak),
        line_height: lh,
        ..Default::default()
    };
    let code_size = if size <= 12.0 {
        11.0
    } else if size >= 16.0 {
        14.0
    } else if size >= 14.0 {
        13.0
    } else {
        12.0
    };
    let code_bg = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.surface_subtle()
    } else {
        pal.hover
    };
    let code_fg = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.accent
    } else {
        pal.brand_ink()
    };
    let code_fmt = TextFormat {
        font_id: FontId::new(code_size, FontFamily::Monospace),
        color: code_fg,
        background: code_bg,
        line_height: lh,
        ..Default::default()
    };
    let link_fmt = TextFormat {
        font_id: if base_bold {
            ui_kit::medium_in(ctx, size)
        } else {
            FontId::proportional(size)
        },
        color: pal.info_fg,
        underline: Stroke::new(1.0_f32, pal.info_fg.gamma_multiply(0.65)),
        line_height: lh,
        ..Default::default()
    };

    let mut links = Vec::new();
    let mut char_cursor = 0usize;
    let mut prev_was_code = false;
    let mut prev_ended_ws = true;

    for span in parse_inlines(text) {
        match span {
            InlineSpan::Text(t) => {
                let lead = if prev_was_code && !t.starts_with(char::is_whitespace) {
                    2.0
                } else {
                    0.0
                };
                job.append(&t, lead, normal_fmt.clone());
                char_cursor += t.chars().count();
                prev_was_code = false;
                prev_ended_ws = t.chars().next_back().is_none_or(char::is_whitespace);
            }
            InlineSpan::Bold(t) => {
                let lead = if prev_was_code { 2.0 } else { 0.0 };
                job.append(&t, lead, bold_fmt.clone());
                char_cursor += t.chars().count();
                prev_was_code = false;
                prev_ended_ws = t.chars().next_back().is_none_or(char::is_whitespace);
            }
            InlineSpan::Italic(t) => {
                let lead = if prev_was_code { 2.0 } else { 0.0 };
                job.append(&t, lead, italic_fmt.clone());
                char_cursor += t.chars().count();
                prev_was_code = false;
                prev_ended_ws = t.chars().next_back().is_none_or(char::is_whitespace);
            }
            InlineSpan::Strike(t) => {
                let lead = if prev_was_code { 2.0 } else { 0.0 };
                job.append(&t, lead, strike_fmt.clone());
                char_cursor += t.chars().count();
                prev_was_code = false;
                prev_ended_ws = t.chars().next_back().is_none_or(char::is_whitespace);
            }
            InlineSpan::Code(code) => {
                // 使用 leading_space 留出视觉微间距，绝不往实际文本插入 \u{2009}，确保复制公式零污染
                let lead = if char_cursor > 0 && !prev_ended_ws {
                    2.0
                } else {
                    0.0
                };
                job.append(&code, lead, code_fmt.clone());
                char_cursor += code.chars().count();
                prev_was_code = true;
                prev_ended_ws = false;
            }
            InlineSpan::Link { label, url } => {
                let lead = if prev_was_code { 2.0 } else { 0.0 };
                let char_len = label.chars().count();
                if is_safe_http_url(&url) {
                    let start = char_cursor;
                    job.append(&label, lead, link_fmt.clone());
                    links.push((start, start + char_len, url));
                } else {
                    // 非 http(s) 链接不画误导性蓝色下划线，避免伪装可点击
                    job.append(&label, lead, normal_fmt.clone());
                }
                char_cursor += char_len;
                prev_was_code = false;
                prev_ended_ws = label.chars().next_back().is_none_or(char::is_whitespace);
            }
        }
    }

    (job, links)
}

fn hit_test_link<'a>(
    galley: &egui::Galley,
    local: Vec2,
    links: &'a [(usize, usize, String)],
) -> Option<&'a str> {
    if links.is_empty() {
        return None;
    }
    let pt = egui::pos2(local.x, local.y);
    if !galley.rows.iter().any(|row| row.rect.contains(pt)) {
        return None;
    }
    let idx = galley.cursor_from_pos(local).ccursor.index;
    for (start, end, url) in links {
        if idx >= *start && idx < *end {
            return Some(url.as_str());
        }
        if idx == *end && *end > *start {
            let last_r = galley.pos_from_ccursor(egui::text::CCursor::new(end - 1));
            let end_r = galley.pos_from_ccursor(egui::text::CCursor::new(*end));
            if pt.y >= last_r.top() && pt.y <= last_r.bottom() && pt.x <= end_r.right() + 0.5 {
                return Some(url.as_str());
            }
        }
    }
    None
}

#[derive(Clone)]
struct PreparedInline {
    job: LayoutJob,
    links: Vec<(usize, usize, String)>,
    galley: Option<(u32, egui::Align, std::sync::Arc<egui::Galley>)>,
}

impl PreparedInline {
    fn clear_galley(&mut self) {
        self.galley = None;
    }
}

#[derive(Clone)]
struct PreparedOrderedList {
    marker_w: f32,
    marker_font: FontId,
    items: Vec<PreparedInline>,
}

const CODE_BLOCK_CHUNK_LINES: usize = 48;
const TABLE_COL_W_HYSTERESIS_PX: f32 = 24.0;

#[derive(Clone)]
struct PreparedCodeChunk {
    text: String,
    job: LayoutJob,
    galley: Option<std::sync::Arc<egui::Galley>>,
}

#[derive(Clone)]
struct PreparedCodeBlock {
    lang_job_normal: LayoutJob,
    lang_job_copied: LayoutJob,
    chunks: Vec<PreparedCodeChunk>,
    /// Start byte offset of each chunk inside `MdBlock::CodeBlock.code` (F46).
    chunk_byte_starts: Vec<usize>,
    lang_galley_normal: Option<std::sync::Arc<egui::Galley>>,
    lang_galley_copied: Option<std::sync::Arc<egui::Galley>>,
}

#[derive(Clone)]
struct PreparedTableCell {
    inline: PreparedInline,
    display_len: usize,
}

#[derive(Clone)]
struct PreparedTable {
    inner_w: f32,
    table_w: f32,
    col_ws: Vec<f32>,
    /// Per-column max `display_len` across header cells plus the first
    /// `committed_weight_rows` body rows, enabling O(delta) width checks on
    /// streaming appends (F46).
    committed_weights: Vec<usize>,
    committed_weight_rows: usize,
    meta_job: LayoutJob,
    meta_galley: Option<std::sync::Arc<egui::Galley>>,
    header_cells: Vec<PreparedTableCell>,
    body_rows: Vec<Vec<PreparedTableCell>>,
    row_heights: Vec<Option<f32>>,
}

#[derive(Clone)]
enum PreparedBlock {
    Heading(PreparedInline),
    Paragraph(PreparedInline),
    BulletList(Vec<PreparedInline>),
    OrderedList(PreparedOrderedList),
    CodeBlock(PreparedCodeBlock),
    Table(PreparedTable),
    Blockquote(PreparedInline),
    Rule,
}

impl PreparedBlock {
    fn clear_galleys(&mut self) {
        match self {
            Self::Heading(inline) | Self::Paragraph(inline) | Self::Blockquote(inline) => {
                inline.clear_galley();
            }
            Self::BulletList(items) => {
                for item in items {
                    item.clear_galley();
                }
            }
            Self::OrderedList(list) => {
                for item in &mut list.items {
                    item.clear_galley();
                }
            }
            Self::CodeBlock(code) => {
                code.lang_galley_normal = None;
                code.lang_galley_copied = None;
                for chunk in &mut code.chunks {
                    chunk.galley = None;
                }
            }
            Self::Table(table) => {
                table.meta_galley = None;
                for cell in &mut table.header_cells {
                    cell.inline.clear_galley();
                }
                for row in &mut table.body_rows {
                    for cell in row {
                        cell.inline.clear_galley();
                    }
                }
            }
            Self::Rule => {}
        }
    }
}

struct CachedBlock {
    block: MdBlock,
    prepared: Option<PreparedBlock>,
    measured_height: Option<f32>,
    measured_has_top_pad: bool,
}

impl CachedBlock {
    fn new(block: MdBlock, prepared: Option<PreparedBlock>) -> Self {
        Self {
            block,
            prepared,
            measured_height: None,
            measured_has_top_pad: false,
        }
    }

    fn invalidate_layout(&mut self) {
        self.prepared = None;
        self.measured_height = None;
    }

    fn invalidate_galleys(&mut self) {
        if let Some(prep) = self.prepared.as_mut() {
            prep.clear_galleys();
        }
        self.measured_height = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct StyleSig {
    avail_w_bits: u32,
    base_size_bits: u32,
    base_color: Color32,
    theme: u8,
    resolved_theme: u8,
    accent_preset: u8,
    dark_mode: bool,
    is_en: bool,
    pixels_per_point_bits: u32,
    system_fonts_gen: u64,
    font_families_sig: u64,
    text: Color32,
    text_weak: Color32,
    accent: Color32,
    accent_tint: Color32,
    info_fg: Color32,
    hover: Color32,
    page_bg: Color32,
    card_bg: Color32,
    card_border: Color32,
    dialog_bg: Color32,
    header_bg: Color32,
    grid_bg: Color32,
    grid_line: Color32,
}

impl StyleSig {
    fn capture(ctx: &egui::Context, avail_w: f32, base_size: f32, base_color: Color32, pal: ThemePalette) -> Self {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        ui_kit::ui_bold_in(ctx, 16.0).family.hash(&mut h);
        ui_kit::ui_bold_in(ctx, base_size).family.hash(&mut h);
        ui_kit::medium_in(ctx, 11.0).family.hash(&mut h);
        ui_kit::medium_in(ctx, 12.0).family.hash(&mut h);
        ui_kit::medium_in(ctx, base_size).family.hash(&mut h);
        ui_kit::medium_in(ctx, 14.0).family.hash(&mut h);
        ui_kit::ui_italic_in(ctx, base_size)
            .map(|f| f.family)
            .hash(&mut h);
        Self {
            avail_w_bits: avail_w.to_bits(),
            base_size_bits: base_size.to_bits(),
            base_color,
            theme: pal.theme as u8,
            resolved_theme: pal.theme.resolve() as u8,
            accent_preset: pal.accent_preset as u8,
            dark_mode: ctx.style().visuals.dark_mode,
            is_en: crate::i18n::is_en(),
            pixels_per_point_bits: ctx.pixels_per_point().to_bits(),
            system_fonts_gen: crate::system_fonts::generation(),
            font_families_sig: h.finish(),
            text: pal.text,
            text_weak: pal.text_weak,
            accent: pal.accent,
            accent_tint: pal.accent_tint,
            info_fg: pal.info_fg,
            hover: pal.hover,
            page_bg: pal.page_bg,
            card_bg: pal.card_bg,
            card_border: pal.card_border,
            dialog_bg: pal.dialog_bg,
            header_bg: pal.header_bg,
            grid_bg: pal.grid_bg,
            grid_line: pal.grid_line,
        }
    }
}

struct CachedMarkdownMessage {
    cached_text: String,
    finalized_end_byte: usize,
    finalized: Vec<CachedBlock>,
    tail: Vec<CachedBlock>,
    open_tail: Option<OpenTailCursor>,
    style_sig: Option<StyleSig>,
    font_atlas: crate::grid_render_cache::FontAtlasId,
    last_frame_seq: u64,
    last_use_seq: u64,
}

impl CachedMarkdownMessage {
    fn new(
        text: &str,
        style_sig: StyleSig,
        font_atlas: crate::grid_render_cache::FontAtlasId,
        frame_seq: u64,
        use_seq: u64,
    ) -> Self {
        let mut entry = Self {
            cached_text: text.to_owned(),
            finalized_end_byte: 0,
            finalized: Vec::new(),
            tail: Vec::new(),
            open_tail: None,
            style_sig: Some(style_sig),
            font_atlas,
            last_frame_seq: frame_seq,
            last_use_seq: use_seq,
        };
        entry.reparse_all_blocks();
        entry
    }

    fn invalidate_all_layouts(
        &mut self,
        style_sig: StyleSig,
        font_atlas: crate::grid_render_cache::FontAtlasId,
    ) {
        for b in &mut self.finalized {
            b.invalidate_layout();
        }
        for b in &mut self.tail {
            b.invalidate_layout();
        }
        self.style_sig = Some(style_sig);
        self.font_atlas = font_atlas;
    }

    fn invalidate_all_galleys(&mut self, font_atlas: crate::grid_render_cache::FontAtlasId) {
        for b in &mut self.finalized {
            b.invalidate_galleys();
        }
        for b in &mut self.tail {
            b.invalidate_galleys();
        }
        self.font_atlas = font_atlas;
    }

    fn reparse_all_blocks(&mut self) {
        self.finalized.clear();
        self.tail.clear();
        self.open_tail = None;
        self.finalized_end_byte = 0;
        let parsed = parse_blocks_spanned(&self.cached_text);
        let mut promoting = true;
        let mut last_open_tail = None;
        for sb in parsed {
            let open_tail = sb.open_tail;
            let cb = CachedBlock::new(sb.block, None);
            if promoting && sb.finalized {
                self.finalized_end_byte = sb.end_byte;
                self.finalized.push(cb);
            } else {
                promoting = false;
                self.tail.push(cb);
                last_open_tail = open_tail;
            }
        }
        if self.tail.len() == 1 {
            self.open_tail = last_open_tail;
        }
    }

    /// Attempts an O(delta) incremental line-append update for a trailing
    /// unclosed fenced code block or open table (F46). Returns `false` when
    /// the delta closes a fence, breaks a table, or otherwise requires the
    /// standard tail reparse.
    fn try_append_open_tail(&mut self, ui: &egui::Ui, pal: ThemePalette, avail_w: f32) -> bool {
        if self.tail.len() != 1 {
            self.open_tail = None;
            return false;
        }
        let Some(cursor) = self.open_tail.as_mut() else {
            return false;
        };
        let cb = &mut self.tail[0];
        match (cursor, &mut cb.block) {
            (
                OpenTailCursor::CodeBlock {
                    fence_ch,
                    fence_len,
                    line_start_byte,
                    committed_code_len,
                    committed_lines,
                },
                MdBlock::CodeBlock {
                    code,
                    closed: false,
                    ..
                },
            ) => {
                if *line_start_byte > self.cached_text.len() || *committed_code_len > code.len() {
                    return false;
                }
                let slice = &self.cached_text[*line_start_byte..];
                if slice.is_empty() {
                    return true;
                }
                let new_lines = split_lines_with_spans(slice);
                if new_lines
                    .iter()
                    .any(|ls| is_fence_close(ls.text.trim(), *fence_ch, *fence_len))
                {
                    return false;
                }
                let old_committed_code_len = *committed_code_len;
                let base_line_start = *line_start_byte;
                code.truncate(old_committed_code_len);
                let mut total_lines = *committed_lines;
                for ls in &new_lines {
                    if total_lines > 0 {
                        code.push('\n');
                    }
                    code.push_str(ls.text);
                    total_lines += 1;
                    if ls.complete {
                        *committed_lines = total_lines;
                        *committed_code_len = code.len();
                        *line_start_byte = base_line_start + ls.end_byte;
                    }
                }
                if let Some(PreparedBlock::CodeBlock(prep)) = cb.prepared.as_mut() {
                    update_code_block_incremental(prep, code, old_committed_code_len, pal);
                }
                cb.measured_height = None;
                true
            }
            (
                OpenTailCursor::Table {
                    col_count,
                    line_start_byte,
                    committed_rows,
                },
                MdBlock::Table {
                    alignments, rows, ..
                },
            ) => {
                if *line_start_byte > self.cached_text.len() || *committed_rows > rows.len() {
                    return false;
                }
                let slice = &self.cached_text[*line_start_byte..];
                if slice.is_empty() {
                    return true;
                }
                let new_lines = split_lines_with_spans(slice);
                for ls in &new_lines {
                    let row_trim = ls.text.trim();
                    if row_trim.is_empty()
                        || !ls.text.contains('|')
                        || parse_fence_open(row_trim).is_some()
                        || parse_heading(row_trim).is_some()
                    {
                        return false;
                    }
                }
                let old_committed_rows = *committed_rows;
                let base_line_start = *line_start_byte;
                rows.truncate(old_committed_rows);
                for ls in &new_lines {
                    let mut cells = split_table_row(ls.text);
                    cells.resize(*col_count, String::new());
                    cells.truncate(*col_count);
                    rows.push(cells);
                    if ls.complete {
                        *committed_rows += 1;
                        *line_start_byte = base_line_start + ls.end_byte;
                    }
                }
                let new_committed_rows = *committed_rows;
                if let Some(PreparedBlock::Table(prep)) = cb.prepared.as_mut() {
                    update_table_incremental(
                        prep,
                        ui.ctx(),
                        alignments,
                        rows,
                        old_committed_rows,
                        new_committed_rows,
                        pal,
                        avail_w,
                    );
                }
                cb.measured_height = None;
                true
            }
            _ => {
                self.open_tail = None;
                false
            }
        }
    }

    fn block_count(&self) -> usize {
        self.finalized.len() + self.tail.len()
    }
}

const DEFAULT_MAX_CACHED_MESSAGES: usize = 64;
const DEFAULT_MAX_CACHED_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_IDLE_FRAMES: u64 = 600;

/// AI 聊天流按消息与按块粒度的 Markdown 解析 + `LayoutJob` + 高度裁剪缓存。
///
/// - 已完成消息：`(text, avail_w, style_sig)` 稳定时零 `parse_blocks` / `parse_inlines` / `LayoutJob` 重建。
/// - 流式增量消息：已冻结的前缀块完全复用，仅重解析/重建末尾活跃块，并在列表与表格末尾增量复用未变更条目/行。
/// - 块级视口裁剪：已测量高度且完全滚出 `ui.clip_rect()` 的块仅 `allocate_space`，跳过绘制与字形排版。
/// - 内存有界（M9）：受最大条数、最大缓存文本字节数及空闲帧淘汰约束，清空对话或关闭面板时主动释放。
pub(crate) struct MarkdownRenderCache {
    entries: HashMap<egui::Id, CachedMarkdownMessage>,
    frame_seq: u64,
    use_seq: u64,
    total_text_bytes: usize,
    max_entries: usize,
    max_text_bytes: usize,
    max_idle_frames: u64,
    #[cfg(test)]
    last_frame_culled_blocks: usize,
    #[cfg(test)]
    last_frame_rendered_blocks: usize,
}

impl Default for MarkdownRenderCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            frame_seq: 0,
            use_seq: 0,
            total_text_bytes: 0,
            max_entries: DEFAULT_MAX_CACHED_MESSAGES,
            max_text_bytes: DEFAULT_MAX_CACHED_BYTES,
            max_idle_frames: DEFAULT_MAX_IDLE_FRAMES,
            #[cfg(test)]
            last_frame_culled_blocks: 0,
            #[cfg(test)]
            last_frame_rendered_blocks: 0,
        }
    }
}

impl MarkdownRenderCache {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.total_text_bytes = 0;
    }

    pub(crate) fn begin_frame(&mut self) {
        self.frame_seq = self.frame_seq.wrapping_add(1);
    }

    pub(crate) fn prune_stale(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let now = self.frame_seq;
        let max_idle = self.max_idle_frames;
        let mut freed = 0usize;
        self.entries.retain(|_, entry| {
            let keep = now.saturating_sub(entry.last_frame_seq) <= max_idle;
            if !keep {
                freed += entry.cached_text.len();
            }
            keep
        });
        self.total_text_bytes = self.total_text_bytes.saturating_sub(freed);
    }

    fn evict_if_needed(&mut self, keep_key: egui::Id) {
        while self.entries.len() > self.max_entries
            || (self.total_text_bytes > self.max_text_bytes && self.entries.len() > 1)
        {
            let victim = self
                .entries
                .iter()
                .filter(|&(&id, _)| id != keep_key)
                .min_by_key(|(_, e)| e.last_use_seq)
                .map(|(&id, _)| id);
            let Some(victim_id) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_id) {
                self.total_text_bytes = self
                    .total_text_bytes
                    .saturating_sub(removed.cached_text.len());
            }
        }
    }

    #[cfg(test)]
    fn with_limits(max_entries: usize, max_text_bytes: usize, max_idle_frames: u64) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_text_bytes: max_text_bytes.max(1),
            max_idle_frames,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_text_bytes(&self) -> usize {
        self.total_text_bytes
    }
}

fn build_prepared_inline(
    ctx: &egui::Context,
    text: &str,
    size: f32,
    color: Color32,
    pal: ThemePalette,
    max_w: f32,
    base_bold: bool,
    halign: egui::Align,
) -> PreparedInline {
    let (mut job, links) =
        build_inline_job_with_links(ctx, text, size, color, pal, max_w, base_bold);
    job.halign = halign;
    PreparedInline {
        job,
        links,
        galley: None,
    }
}

fn build_heading_inline(
    ctx: &egui::Context,
    level: u8,
    text: &str,
    pal: ThemePalette,
    max_width: f32,
) -> PreparedInline {
    record_layout_job_build();
    let (h_size, font, code_size) = match level {
        1 => (16.0, ui_kit::ui_bold_in(ctx, 16.0), 14.0),
        2 => (14.0, ui_kit::medium_in(ctx, 14.0), 13.0),
        _ => (13.0, ui_kit::medium_in(ctx, 13.0), 12.0),
    };
    let mut job = LayoutJob::default();
    job.wrap.max_width = max_width.max(40.0);
    let fmt = TextFormat {
        font_id: font.clone(),
        color: pal.text,
        line_height: Some(line_height_for(h_size)),
        ..Default::default()
    };
    let link_fmt = TextFormat {
        font_id: font,
        color: pal.info_fg,
        underline: Stroke::new(1.0_f32, pal.info_fg.gamma_multiply(0.65)),
        line_height: Some(line_height_for(h_size)),
        ..Default::default()
    };
    let (code_bg, code_fg) = if pal.theme == crate::theme::AppTheme::HighContrast {
        (pal.surface_subtle(), pal.accent)
    } else {
        (pal.hover, pal.brand_ink())
    };
    let code_fmt = TextFormat {
        font_id: FontId::new(code_size, FontFamily::Monospace),
        color: code_fg,
        background: code_bg,
        line_height: Some(line_height_for(h_size)),
        ..Default::default()
    };

    let mut links = Vec::new();
    let mut char_cursor = 0usize;
    let mut prev_was_code = false;
    let mut prev_ended_ws = true;
    // 标题内同样兼容 ** / ` 剥离与代码徽章（零 \u{2009} 字符污染）
    for span in parse_inlines(text) {
        match span {
            InlineSpan::Code(code) => {
                let lead = if char_cursor > 0 && !prev_ended_ws {
                    2.0
                } else {
                    0.0
                };
                job.append(&code, lead, code_fmt.clone());
                char_cursor += code.chars().count();
                prev_was_code = true;
                prev_ended_ws = false;
            }
            InlineSpan::Link { label, url } => {
                let lead = if prev_was_code { 2.0 } else { 0.0 };
                let char_len = label.chars().count();
                if is_safe_http_url(&url) {
                    let start = char_cursor;
                    job.append(&label, lead, link_fmt.clone());
                    links.push((start, start + char_len, url));
                } else {
                    job.append(&label, lead, fmt.clone());
                }
                char_cursor += char_len;
                prev_was_code = false;
                prev_ended_ws = label.chars().next_back().is_none_or(char::is_whitespace);
            }
            InlineSpan::Text(t)
            | InlineSpan::Bold(t)
            | InlineSpan::Italic(t)
            | InlineSpan::Strike(t) => {
                let lead = if prev_was_code && !t.starts_with(char::is_whitespace) {
                    2.0
                } else {
                    0.0
                };
                job.append(&t, lead, fmt.clone());
                char_cursor += t.chars().count();
                prev_was_code = false;
                prev_ended_ws = t.chars().next_back().is_none_or(char::is_whitespace);
            }
        }
    }
    PreparedInline {
        job,
        links,
        galley: None,
    }
}

fn render_prepared_inline(
    ui: &mut egui::Ui,
    prepared: &mut PreparedInline,
    tip_salt: &str,
    selectable: bool,
) {
    let (wrap_w, halign, justify) = if prepared.links.is_empty() {
        (
            ui.available_width(),
            ui.layout().horizontal_placement(),
            ui.layout().horizontal_justify(),
        )
    } else {
        (prepared.job.wrap.max_width, prepared.job.halign, prepared.job.justify)
    };
    let w_bits = wrap_w.to_bits();
    let galley = if let Some((cw, ca, g)) = &prepared.galley
        && *cw == w_bits
        && *ca == halign
    {
        std::sync::Arc::clone(g)
    } else {
        let mut job = prepared.job.clone();
        job.wrap.max_width = wrap_w;
        job.halign = halign;
        job.justify = justify;
        record_galley_build();
        let g = ui.fonts(|f| f.layout_job(job));
        prepared.galley = Some((w_bits, halign, std::sync::Arc::clone(&g)));
        g
    };

    if prepared.links.is_empty() {
        ui.add(egui::Label::new(galley).selectable(selectable));
        return;
    }
    let mut label = egui::Label::new(std::sync::Arc::clone(&galley)).selectable(selectable);
    if !selectable {
        label = label.sense(Sense::click());
    }
    let resp = ui.add(label);
    let galley_pos = match galley.job.halign {
        egui::Align::LEFT => resp.rect.left_top(),
        egui::Align::Center => resp.rect.center_top(),
        egui::Align::RIGHT => resp.rect.right_top(),
    };
    if let Some(hover_pos) = resp.hover_pos() {
        if let Some(url) = hit_test_link(&galley, hover_pos - galley_pos, &prepared.links) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            egui::show_tooltip_text(
                ui.ctx(),
                ui.layer_id(),
                resp.id.with(tip_salt),
                url,
            );
        }
    }
    if resp.clicked() {
        if let Some(click_pos) = resp.interact_pointer_pos() {
            if let Some(url) = hit_test_link(&galley, click_pos - galley_pos, &prepared.links) {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
            }
        }
    }
}

fn prepare_bullet_list(
    ctx: &egui::Context,
    items: &[String],
    base_size: f32,
    color: Color32,
    pal: ThemePalette,
    avail_w: f32,
    prev: Option<(&[String], Vec<PreparedInline>)>,
) -> Vec<PreparedInline> {
    let item_max_w = (avail_w.max(60.0) - 14.0).max(40.0);
    let mut out = Vec::with_capacity(items.len());
    let mut prev_iter = prev.map(|(old_items, old_prep)| old_items.iter().zip(old_prep));
    let mut matching_prefix = true;
    for item in items {
        if matching_prefix
            && let Some(ref mut it) = prev_iter
            && let Some((old_text, old_inline)) = it.next()
            && old_text == item
        {
            out.push(old_inline);
            continue;
        }
        matching_prefix = false;
        out.push(build_prepared_inline(
            ctx,
            item,
            base_size,
            color,
            pal,
            item_max_w,
            false,
            egui::Align::LEFT,
        ));
    }
    out
}

fn prepare_ordered_list(
    ui: &egui::Ui,
    items: &[(String, String)],
    base_size: f32,
    color: Color32,
    pal: ThemePalette,
    avail_w: f32,
    prev: Option<(&[(String, String)], PreparedOrderedList)>,
) -> PreparedOrderedList {
    let marker_font = ui_kit::medium_in(ui.ctx(), 12.0);
    let max_mw = ui.fonts(|f| {
        items
            .iter()
            .map(|(m, _)| {
                f.layout_no_wrap(m.clone(), marker_font.clone(), Color32::PLACEHOLDER)
                    .size()
                    .x
            })
            .fold(14.0_f32, f32::max)
    });
    let marker_w = (max_mw + 6.0).ceil().max(22.0);
    let item_max_w = (avail_w.max(60.0) - marker_w).max(40.0);
    let can_reuse = prev
        .as_ref()
        .is_some_and(|(_, old)| old.marker_w.to_bits() == marker_w.to_bits());
    let mut prev_iter = if can_reuse {
        prev.map(|(old_items, old_prep)| old_items.iter().zip(old_prep.items))
    } else {
        None
    };
    let mut matching_prefix = true;
    let mut out = Vec::with_capacity(items.len());
    for (marker, item) in items {
        if matching_prefix
            && let Some(ref mut it) = prev_iter
            && let Some(((old_m, old_t), old_inline)) = it.next()
            && old_m == marker
            && old_t == item
        {
            out.push(old_inline);
            continue;
        }
        matching_prefix = false;
        out.push(build_prepared_inline(
            ui.ctx(),
            item,
            base_size,
            color,
            pal,
            item_max_w,
            false,
            egui::Align::LEFT,
        ));
    }
    PreparedOrderedList {
        marker_w,
        marker_font,
        items: out,
    }
}

fn split_code_chunks_with_starts(code: &str) -> Vec<(usize, &str)> {
    if code.is_empty() {
        return vec![(0, "")];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut lines = 0usize;
    for (idx, b) in code.bytes().enumerate() {
        if b == b'\n' {
            lines += 1;
            if lines >= CODE_BLOCK_CHUNK_LINES {
                out.push((start, &code[start..idx]));
                start = idx + 1;
                lines = 0;
            }
        }
    }
    if start < code.len() || out.is_empty() {
        out.push((start, &code[start..]));
    }
    out
}

fn update_code_block_incremental(
    prep: &mut PreparedCodeBlock,
    code: &str,
    old_committed_code_len: usize,
    pal: ThemePalette,
) {
    // Retain every chunk that ended strictly before the mutated tail offset.
    // Note that a full chunk ending at `old_committed_code_len` itself may gain
    // a following chunk if a newline is appended right after it, while any
    // chunk strictly before `keep` is completely immutable.
    let mut keep = prep.chunks.len().saturating_sub(1);
    while keep > 0
        && prep
            .chunk_byte_starts
            .get(keep)
            .is_none_or(|&start| start > old_committed_code_len)
    {
        keep -= 1;
    }
    let start_byte = if keep < prep.chunk_byte_starts.len() {
        prep.chunk_byte_starts[keep]
    } else {
        0
    };
    prep.chunks.truncate(keep);
    prep.chunk_byte_starts.truncate(keep);
    if keep > 0 && start_byte >= code.len() {
        return;
    }
    let tail_slice = &code[start_byte..];
    for (rel_start, slice) in split_code_chunks_with_starts(tail_slice) {
        let job = build_code_chunk_job(slice, pal);
        prep.chunks.push(PreparedCodeChunk {
            text: slice.to_owned(),
            job,
            galley: None,
        });
        prep.chunk_byte_starts.push(start_byte + rel_start);
    }
}

fn build_code_chunk_job(chunk: &str, pal: ThemePalette) -> LayoutJob {
    record_layout_job_build();
    let mut code_job = LayoutJob::default();
    code_job.wrap.max_width = f32::INFINITY;
    code_job.append(
        chunk,
        0.0,
        TextFormat {
            font_id: FontId::new(12.0, FontFamily::Monospace),
            color: pal.text,
            line_height: Some(18.0),
            ..Default::default()
        },
    );
    code_job
}

fn prepare_code_block(
    ctx: &egui::Context,
    lang: &str,
    code: &str,
    pal: ThemePalette,
    avail_w: f32,
    prev: Option<(&str, PreparedCodeBlock)>,
) -> PreparedCodeBlock {
    let cp = markdown_code_palette(pal);
    let hdr_w = (avail_w - 2.0).max(60.0);
    let lang_lbl = if lang.is_empty() {
        crate::i18n::pick("代码 / 公式", "Code / Formula")
    } else {
        lang
    };
    let is_en = crate::i18n::is_en();
    let copy_w_normal = if is_en { 44.0 } else { 38.0 };
    let copy_w_copied = if is_en { 60.0 } else { 54.0 };
    let lang_font = ui_kit::medium_in(ctx, 11.0);

    let (
        lang_job_normal,
        lang_job_copied,
        lang_galley_normal,
        lang_galley_copied,
        prev_chunks,
    ) = if let Some((old_lang, old_prep)) = prev
        && old_lang == lang
    {
        (
            old_prep.lang_job_normal,
            old_prep.lang_job_copied,
            old_prep.lang_galley_normal,
            old_prep.lang_galley_copied,
            Some(old_prep.chunks),
        )
    } else {
        record_layout_job_build();
        let mut lang_job_normal =
            LayoutJob::simple_singleline(lang_lbl.to_owned(), lang_font.clone(), cp.lang_fg);
        lang_job_normal.wrap =
            egui::text::TextWrapping::truncate_at_width((hdr_w - copy_w_normal - 22.0).max(24.0));

        let mut lang_job_copied = lang_job_normal.clone();
        lang_job_copied.wrap =
            egui::text::TextWrapping::truncate_at_width((hdr_w - copy_w_copied - 22.0).max(24.0));

        (lang_job_normal, lang_job_copied, None, None, None)
    };

    let raw_chunks = split_code_chunks_with_starts(code);
    let mut chunks = Vec::with_capacity(raw_chunks.len());
    let mut chunk_byte_starts = Vec::with_capacity(raw_chunks.len());
    let mut old_iter = prev_chunks.into_iter().flatten();
    let mut matching_prefix = true;
    for (byte_start, slice) in raw_chunks {
        chunk_byte_starts.push(byte_start);
        if matching_prefix
            && let Some(old_chunk) = old_iter.next()
            && old_chunk.text == slice
        {
            chunks.push(old_chunk);
            continue;
        }
        matching_prefix = false;
        let job = build_code_chunk_job(slice, pal);
        chunks.push(PreparedCodeChunk {
            text: slice.to_owned(),
            job,
            galley: None,
        });
    }

    PreparedCodeBlock {
        lang_job_normal,
        lang_job_copied,
        chunks,
        chunk_byte_starts,
        lang_galley_normal,
        lang_galley_copied,
    }
}

fn compute_table_col_ws(
    weights: &[usize],
    inner_w: f32,
    prev_layout: Option<(f32, &[f32])>,
) -> (Vec<f32>, f32) {
    let ncols = weights.len().max(1);
    let total_weight: f32 = weights.iter().map(|&w| w as f32).sum::<f32>().max(1.0);
    const MIN_COL_W: f32 = 68.0;
    let min_total = MIN_COL_W * ncols as f32;
    let target_w = inner_w.max(min_total);
    let mut col_ws: Vec<f32> = weights
        .iter()
        .map(|&w| (target_w * (w as f32 / total_weight)).max(MIN_COL_W))
        .collect();
    let sum_w: f32 = col_ws.iter().sum();
    if sum_w > target_w && min_total <= inner_w {
        let surplus: f32 = col_ws.iter().map(|&w| (w - MIN_COL_W).max(0.0)).sum();
        let excess = sum_w - target_w;
        if surplus > 0.0 {
            let keep = ((surplus - excess) / surplus).clamp(0.0, 1.0);
            for w in &mut col_ws {
                *w = MIN_COL_W + (*w - MIN_COL_W).max(0.0) * keep;
            }
        }
    }
    if min_total <= inner_w {
        // 避免浮点舍入误差让刚好放得下的表格多出 0.1px 横向滚动条
        let sum_after: f32 = col_ws.iter().sum();
        if sum_after > inner_w - 0.5
            && let Some(max_col) = col_ws.iter_mut().max_by(|a, b| a.total_cmp(b))
        {
            *max_col = (*max_col - (sum_after - (inner_w - 0.5))).max(MIN_COL_W);
        }
    }
    // Stabilize streaming column widths: keep previous `col_ws` when `inner_w`
    // and column count are unchanged and column shifts stay within hysteresis
    // (`max(24px, 8% of inner_w)`), avoiding O(R^2) galley/height invalidation
    // as rows append one by one during streaming.
    if let Some((old_inner_w, old_ws)) = prev_layout
        && (old_inner_w - inner_w).abs() < 0.5
        && old_ws.len() == col_ws.len()
    {
        let threshold = (inner_w * 0.08).max(TABLE_COL_W_HYSTERESIS_PX);
        let max_delta = old_ws
            .iter()
            .zip(&col_ws)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        if max_delta < threshold {
            col_ws = old_ws.to_vec();
        }
    }
    let table_w: f32 = col_ws.iter().sum::<f32>().min(if min_total <= inner_w {
        inner_w
    } else {
        f32::INFINITY
    });
    (col_ws, table_w)
}

fn build_table_meta_job(row_count: usize, ncols: usize, inner_w: f32, pal: ThemePalette) -> LayoutJob {
    let copy_w = if crate::i18n::is_en() { 64.0_f32 } else { 54.0_f32 };
    let table_meta = if crate::i18n::is_en() {
        format!("Table · {} rows × {} cols", row_count, ncols)
    } else {
        format!("表格 · {} 行 × {} 列", row_count, ncols)
    };
    let meta_max_w = (inner_w - copy_w - 19.0).max(24.0);
    record_layout_job_build();
    let mut meta_job =
        LayoutJob::simple_singleline(table_meta, FontId::proportional(11.0), pal.text_weak);
    meta_job.wrap = egui::text::TextWrapping::truncate_at_width(meta_max_w);
    meta_job
}

#[allow(clippy::too_many_arguments)]
fn update_table_incremental(
    prep: &mut PreparedTable,
    ctx: &egui::Context,
    alignments: &[TableAlign],
    rows: &[Vec<String>],
    old_committed_rows: usize,
    new_committed_rows: usize,
    pal: ThemePalette,
    avail_w: f32,
) {
    let ncols = prep.header_cells.len().max(1);
    let inner_w = (avail_w - 2.0).max(80.0);

    // If `committed_weights` previously folded in a trailing incomplete row
    // (because the initial `prepare_table` saw an incomplete row), rebuild the
    // base weights once up to `old_committed_rows`.
    if prep.committed_weight_rows > old_committed_rows || prep.committed_weights.len() != ncols {
        let mut base = vec![4usize; ncols];
        for (c, cell) in prep.header_cells.iter().enumerate() {
            base[c] = base[c].max(cell.display_len);
        }
        for row in prep.body_rows.iter().take(old_committed_rows) {
            for (c, cell) in row.iter().take(ncols).enumerate() {
                base[c] = base[c].max(cell.display_len);
            }
        }
        prep.committed_weights = base;
        prep.committed_weight_rows = old_committed_rows.min(prep.body_rows.len());
    }

    prep.body_rows.truncate(old_committed_rows);
    prep.row_heights.truncate(old_committed_rows);

    for (ri, row) in rows.iter().enumerate().skip(old_committed_rows) {
        let mut cells = Vec::with_capacity(ncols);
        for ci in 0..ncols {
            let cell_txt = row.get(ci).map(String::as_str).unwrap_or("");
            let align = alignments.get(ci).copied().unwrap_or(TableAlign::Left);
            let cell = prepare_table_cell(ctx, cell_txt, pal, false, table_align_to_egui(align));
            if ri < new_committed_rows {
                prep.committed_weights[ci] = prep.committed_weights[ci].max(cell.display_len);
            }
            cells.push(cell);
        }
        prep.body_rows.push(cells);
        prep.row_heights.push(None);
    }
    prep.committed_weight_rows = new_committed_rows.min(prep.body_rows.len());

    let mut weights = prep.committed_weights.clone();
    for row in prep.body_rows.iter().skip(prep.committed_weight_rows) {
        for (c, cell) in row.iter().take(ncols).enumerate() {
            weights[c] = weights[c].max(cell.display_len);
        }
    }

    let (col_ws, table_w) = compute_table_col_ws(&weights, inner_w, Some((prep.inner_w, &prep.col_ws)));
    let col_ws_changed = prep.col_ws.len() != col_ws.len()
        || prep
            .col_ws
            .iter()
            .zip(&col_ws)
            .any(|(a, b)| a.to_bits() != b.to_bits());

    if col_ws_changed {
        prep.inner_w = inner_w;
        prep.table_w = table_w;
        prep.col_ws = col_ws;
        for h in &mut prep.row_heights {
            *h = None;
        }
        for (ci, cell) in prep.header_cells.iter_mut().enumerate() {
            let next_w = (prep.col_ws[ci] - 16.0).max(20.0).max(40.0);
            if cell.inline.job.wrap.max_width.to_bits() != next_w.to_bits() {
                cell.inline.job.wrap.max_width = next_w;
                cell.inline.clear_galley();
            }
        }
        for row in &mut prep.body_rows {
            for (ci, cell) in row.iter_mut().enumerate() {
                let next_w = (prep.col_ws[ci] - 16.0).max(20.0).max(40.0);
                if cell.inline.job.wrap.max_width.to_bits() != next_w.to_bits() {
                    cell.inline.job.wrap.max_width = next_w;
                    cell.inline.clear_galley();
                }
            }
        }
    } else {
        prep.inner_w = inner_w;
        prep.table_w = table_w;
        for row in prep.body_rows.iter_mut().skip(old_committed_rows) {
            for (ci, cell) in row.iter_mut().enumerate() {
                let next_w = (prep.col_ws[ci] - 16.0).max(20.0).max(40.0);
                if cell.inline.job.wrap.max_width.to_bits() != next_w.to_bits() {
                    cell.inline.job.wrap.max_width = next_w;
                    cell.inline.clear_galley();
                }
            }
        }
    }

    prep.meta_job = build_table_meta_job(rows.len(), ncols, inner_w, pal);
    prep.meta_galley = None;
}
#[inline]
fn table_align_to_egui(align: TableAlign) -> egui::Align {
    match align {
        TableAlign::Left => egui::Align::Min,
        TableAlign::Center => egui::Align::Center,
        TableAlign::Right => egui::Align::Max,
    }
}

#[inline]
fn display_len_from_plain(plain: &str) -> usize {
    plain
        .chars()
        .map(|c| if c.is_ascii() { 1 } else { 2 })
        .sum::<usize>()
        .clamp(4, 24)
}

fn prepare_table_cell(
    ctx: &egui::Context,
    cell_txt: &str,
    pal: ThemePalette,
    is_header: bool,
    halign: egui::Align,
) -> PreparedTableCell {
    // 单遍 parse_inlines：同时生成单元格 LayoutJob + 链接范围，并直接从 job.text 计算显示列宽
    let inline = if cell_txt.trim_start().starts_with('=') {
        // In a spreadsheet formula, paired asterisks denote multiplication.
        let mut job = LayoutJob::default();
        job.wrap.max_width = 40.0;
        job.halign = halign;
        job.append(cell_txt, 0.0, TextFormat {
            font_id: FontId::proportional(12.0),
            color: pal.text,
            line_height: Some(line_height_for(12.0)),
            ..Default::default()
        });
        PreparedInline { job, links: Vec::new(), galley: None }
    } else {
        build_prepared_inline(ctx, cell_txt, 12.0, pal.text, pal, 40.0, is_header, halign)
    };
    let display_len = display_len_from_plain(&inline.job.text);
    PreparedTableCell {
        inline,
        display_len,
    }
}

fn prepare_table(
    ctx: &egui::Context,
    headers: &[String],
    alignments: &[TableAlign],
    rows: &[Vec<String>],
    pal: ThemePalette,
    avail_w: f32,
    prev: Option<(&[String], &[TableAlign], &[Vec<String>], PreparedTable)>,
) -> PreparedTable {
    let ncols = headers.len().max(1);
    let inner_w = (avail_w - 2.0).max(80.0);

    let (header_cells, body_rows, prev_layout, mut row_heights) =
        if let Some((old_headers, old_aligns, old_rows, mut old_table)) = prev
            && old_headers == headers
            && old_aligns == alignments
            && old_table.header_cells.len() == ncols
        {
            let header_cells = std::mem::take(&mut old_table.header_cells);
            let old_body = std::mem::take(&mut old_table.body_rows);
            let old_heights = std::mem::take(&mut old_table.row_heights);
            let prev_col_ws = old_table.col_ws;
            let prev_inner_w = old_table.inner_w;

            let mut body_rows = Vec::with_capacity(rows.len());
            let mut row_heights = Vec::with_capacity(rows.len());
            let mut old_iter = old_rows
                .iter()
                .zip(old_body)
                .zip(old_heights.into_iter().chain(std::iter::repeat(None)));
            let mut matching_prefix = true;
            for row in rows {
                if matching_prefix
                    && let Some(((old_row, old_cells), old_h)) = old_iter.next()
                    && old_row == row
                {
                    body_rows.push(old_cells);
                    row_heights.push(old_h);
                    continue;
                }
                matching_prefix = false;
                let mut cells = Vec::with_capacity(ncols);
                for ci in 0..ncols {
                    let cell_txt = row.get(ci).map(String::as_str).unwrap_or("");
                    let align = alignments.get(ci).copied().unwrap_or(TableAlign::Left);
                    cells.push(prepare_table_cell(
                        ctx,
                        cell_txt,
                        pal,
                        false,
                        table_align_to_egui(align),
                    ));
                }
                body_rows.push(cells);
                row_heights.push(None);
            }
            (
                header_cells,
                body_rows,
                Some((prev_inner_w, prev_col_ws)),
                row_heights,
            )
        } else {
            let mut header_cells = Vec::with_capacity(ncols);
            for ci in 0..ncols {
                let cell_txt = headers.get(ci).map(String::as_str).unwrap_or("");
                let align = alignments.get(ci).copied().unwrap_or(TableAlign::Left);
                header_cells.push(prepare_table_cell(
                    ctx,
                    cell_txt,
                    pal,
                    true,
                    table_align_to_egui(align),
                ));
            }
            let mut body_rows = Vec::with_capacity(rows.len());
            for row in rows {
                let mut cells = Vec::with_capacity(ncols);
                for ci in 0..ncols {
                    let cell_txt = row.get(ci).map(String::as_str).unwrap_or("");
                    let align = alignments.get(ci).copied().unwrap_or(TableAlign::Left);
                    cells.push(prepare_table_cell(
                        ctx,
                        cell_txt,
                        pal,
                        false,
                        table_align_to_egui(align),
                    ));
                }
                body_rows.push(cells);
            }
            (header_cells, body_rows, None, vec![None; rows.len()])
        };

    // 按单遍解析得到的去标记内容显示宽度分配列宽，保底最小列宽 68px；宽表自动进入横向滚动而非挤扁至 2 字
    let mut weights = vec![4usize; ncols];
    for (c, cell) in header_cells.iter().enumerate() {
        weights[c] = weights[c].max(cell.display_len);
    }
    for row in &body_rows {
        for (c, cell) in row.iter().take(ncols).enumerate() {
            weights[c] = weights[c].max(cell.display_len);
        }
    }
    let prev_ws_owned = prev_layout.as_ref().map(|(_, ws)| ws.clone());
    let (col_ws, table_w) = compute_table_col_ws(
        &weights,
        inner_w,
        prev_layout
            .as_ref()
            .map(|(old_inner_w, old_ws)| (*old_inner_w, old_ws.as_slice())),
    );

    let col_ws_changed = prev_ws_owned.as_ref().is_none_or(|old| {
        old.len() != col_ws.len()
            || old
                .iter()
                .zip(&col_ws)
                .any(|(a, b)| a.to_bits() != b.to_bits())
    });
    if col_ws_changed {
        for h in &mut row_heights {
            *h = None;
        }
    }

    let mut header_cells = header_cells;
    for (ci, cell) in header_cells.iter_mut().enumerate() {
        let cw = col_ws[ci];
        let next_w = (cw - 16.0).max(20.0).max(40.0);
        if cell.inline.job.wrap.max_width.to_bits() != next_w.to_bits() {
            cell.inline.job.wrap.max_width = next_w;
            cell.inline.clear_galley();
        }
    }
    let mut body_rows = body_rows;
    for row in &mut body_rows {
        for (ci, cell) in row.iter_mut().enumerate() {
            let cw = col_ws[ci];
            let next_w = (cw - 16.0).max(20.0).max(40.0);
            if cell.inline.job.wrap.max_width.to_bits() != next_w.to_bits() {
                cell.inline.job.wrap.max_width = next_w;
                cell.inline.clear_galley();
            }
        }
    }

    let meta_job = build_table_meta_job(rows.len(), ncols, inner_w, pal);
    let committed_weight_rows = body_rows.len();

    PreparedTable {
        inner_w,
        table_w,
        col_ws,
        committed_weights: weights,
        committed_weight_rows,
        meta_job,
        meta_galley: None,
        header_cells,
        body_rows,
        row_heights,
    }
}

fn prepare_block(
    ui: &egui::Ui,
    block: &MdBlock,
    base_size: f32,
    color: Color32,
    pal: ThemePalette,
    avail_w: f32,
    prev: Option<(MdBlock, PreparedBlock)>,
) -> PreparedBlock {
    match block {
        MdBlock::Heading { level, text } => {
            PreparedBlock::Heading(build_heading_inline(ui.ctx(), *level, text, pal, avail_w))
        }
        MdBlock::Paragraph(p) => PreparedBlock::Paragraph(build_prepared_inline(
            ui.ctx(),
            p,
            base_size,
            color,
            pal,
            avail_w,
            false,
            egui::Align::LEFT,
        )),
        MdBlock::BulletList(items) => {
            let prev_items = match prev {
                Some((MdBlock::BulletList(old_items), PreparedBlock::BulletList(old_prep))) => {
                    Some((old_items, old_prep))
                }
                _ => None,
            };
            let prepared = match prev_items {
                Some((old_items, old_prep)) => prepare_bullet_list(
                    ui.ctx(),
                    items,
                    base_size,
                    color,
                    pal,
                    avail_w,
                    Some((&old_items, old_prep)),
                ),
                None => prepare_bullet_list(ui.ctx(), items, base_size, color, pal, avail_w, None),
            };
            PreparedBlock::BulletList(prepared)
        }
        MdBlock::OrderedList(items) => {
            let prev_items = match prev {
                Some((MdBlock::OrderedList(old_items), PreparedBlock::OrderedList(old_prep))) => {
                    Some((old_items, old_prep))
                }
                _ => None,
            };
            let prepared = match prev_items {
                Some((old_items, old_prep)) => prepare_ordered_list(
                    ui,
                    items,
                    base_size,
                    color,
                    pal,
                    avail_w,
                    Some((&old_items, old_prep)),
                ),
                None => prepare_ordered_list(ui, items, base_size, color, pal, avail_w, None),
            };
            PreparedBlock::OrderedList(prepared)
        }
        MdBlock::CodeBlock { lang, code, .. } => {
            let prev_code = match prev {
                Some((
                    MdBlock::CodeBlock { lang: old_lang, .. },
                    PreparedBlock::CodeBlock(old_prep),
                )) => Some((old_lang, old_prep)),
                _ => None,
            };
            let prepared = match prev_code {
                Some((old_lang, old_prep)) => {
                    prepare_code_block(ui.ctx(), lang, code, pal, avail_w, Some((&old_lang, old_prep)))
                }
                None => prepare_code_block(ui.ctx(), lang, code, pal, avail_w, None),
            };
            PreparedBlock::CodeBlock(prepared)
        }
        MdBlock::Table {
            headers,
            alignments,
            rows,
        } => {
            let prev_table = match prev {
                Some((
                    MdBlock::Table {
                        headers: old_h,
                        alignments: old_a,
                        rows: old_r,
                    },
                    PreparedBlock::Table(old_t),
                )) => Some((old_h, old_a, old_r, old_t)),
                _ => None,
            };
            let prepared = match prev_table {
                Some((old_h, old_a, old_r, old_t)) => prepare_table(
                    ui.ctx(),
                    headers,
                    alignments,
                    rows,
                    pal,
                    avail_w,
                    Some((&old_h, &old_a, &old_r, old_t)),
                ),
                None => prepare_table(ui.ctx(), headers, alignments, rows, pal, avail_w, None),
            };
            PreparedBlock::Table(prepared)
        }
        MdBlock::Blockquote(lines) => {
            let quote_text = lines.join("\n");
            let max_w = (avail_w.max(60.0) - 12.0).max(40.0);
            PreparedBlock::Blockquote(build_prepared_inline(
                ui.ctx(),
                &quote_text,
                12.0,
                pal.text_weak,
                pal,
                max_w,
                false,
                egui::Align::LEFT,
            ))
        }
        MdBlock::Rule => PreparedBlock::Rule,
    }
}

fn render_prepared_block(
    ui: &mut egui::Ui,
    root_id: egui::Id,
    bi: usize,
    block: &MdBlock,
    prepared: &mut PreparedBlock,
    base_size: f32,
    pal: ThemePalette,
    avail_w: f32,
    is_sizing: bool,
    selectable: bool,
) {
    match (block, prepared) {
        (MdBlock::Heading { level, .. }, PreparedBlock::Heading(inline)) => {
            if bi > 0 {
                ui.add_space(if *level == 1 { 6.0 } else { 4.0 });
            }
            render_prepared_inline(ui, inline, "md_hlink_tip", selectable);
        }

        (MdBlock::Paragraph(_), PreparedBlock::Paragraph(inline)) => {
            render_prepared_inline(ui, inline, "md_link_tip", selectable);
        }

        (MdBlock::BulletList(_), PreparedBlock::BulletList(items)) => {
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                let row_w = ui.available_width().max(60.0);
                for inline in items.iter_mut() {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        let (mr, _) = ui.allocate_exact_size(
                            Vec2::new(14.0, line_height_for(base_size)),
                            Sense::hover(),
                        );
                        ui.painter().circle_filled(
                            egui::pos2(mr.left() + 5.0, mr.center().y),
                            2.0,
                            pal.text_weak,
                        );
                        ui.vertical(|ui| {
                            ui.set_max_width((row_w - 14.0).max(40.0));
                            render_prepared_inline(ui, inline, "md_link_tip", selectable);
                        });
                    });
                }
            });
        }

        (MdBlock::OrderedList(raw_items), PreparedBlock::OrderedList(prep)) => {
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                let row_w = ui.available_width().max(60.0);
                let marker_w = prep.marker_w;
                for ((marker, _), inline) in raw_items.iter().zip(prep.items.iter_mut()) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        let (mr, _) = ui.allocate_exact_size(
                            Vec2::new(marker_w, line_height_for(base_size)),
                            Sense::hover(),
                        );
                        ui.painter().text(
                            egui::pos2(mr.right() - 5.0, mr.center().y),
                            Align2::RIGHT_CENTER,
                            marker,
                            prep.marker_font.clone(),
                            pal.text_weak,
                        );
                        ui.vertical(|ui| {
                            ui.set_max_width((row_w - marker_w).max(40.0));
                            render_prepared_inline(ui, inline, "md_link_tip", selectable);
                        });
                    });
                }
            });
        }

        (MdBlock::CodeBlock { lang, code, .. }, PreparedBlock::CodeBlock(prep)) => {
            render_code_block_prepared(
                ui,
                root_id.with(("code", bi)),
                lang,
                code,
                prep,
                pal,
                avail_w,
                selectable,
            );
        }

        (MdBlock::Table { alignments, .. }, PreparedBlock::Table(prep)) => {
            render_table_prepared(
                ui,
                root_id.with(("table", bi)),
                alignments,
                prep,
                pal,
                is_sizing,
                selectable,
            );
        }

        (MdBlock::Blockquote(_), PreparedBlock::Blockquote(inline)) => {
            let q_w = ui.available_width().max(60.0);
            let resp = ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.set_max_width((q_w - 12.0).max(40.0));
                    render_prepared_inline(ui, inline, "md_link_tip", selectable);
                });
            });
            let bar = Rect::from_min_max(
                egui::pos2(resp.response.rect.left() + 1.0, resp.response.rect.top() + 2.0),
                egui::pos2(
                    resp.response.rect.left() + 3.5,
                    resp.response.rect.bottom() - 2.0,
                ),
            );
            ui.painter().rect_filled(bar, 1.5, pal.accent_border());
        }

        (MdBlock::Rule, PreparedBlock::Rule) => {
            let (r, _) = ui.allocate_exact_size(Vec2::new(avail_w, 8.0), Sense::hover());
            let y = r.center().y;
            ui.painter().line_segment(
                [egui::pos2(r.left(), y), egui::pos2(r.right(), y)],
                Stroke::new(1.0_f32, pal.chrome_separator()),
            );
        }

        _ => {}
    }
}

/// 在开放式 AI 对话画布上使用消息与块级缓存渲染 Markdown 内容（支持流式增量更新与块级视口裁剪）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_markdown_cached(
    ui: &mut egui::Ui,
    cache: &mut MarkdownRenderCache,
    text: &str,
    base_size: f32,
    color: Color32,
    id_salt: impl std::hash::Hash,
    pal: ThemePalette,
) {
    render_markdown_cached_with_selection(ui, cache, text, base_size, color, id_salt, pal, true);
}

pub(crate) fn render_markdown_cached_with_selection(
    ui: &mut egui::Ui,
    cache: &mut MarkdownRenderCache,
    text: &str,
    base_size: f32,
    color: Color32,
    id_salt: impl std::hash::Hash,
    pal: ThemePalette,
    selectable: bool,
) {
    let root_id = ui.make_persistent_id(id_salt);
    if text.is_empty() {
        if let Some(removed) = cache.entries.remove(&root_id) {
            cache.total_text_bytes = cache
                .total_text_bytes
                .saturating_sub(removed.cached_text.len());
        }
        return;
    }
    let avail_w = ui.available_width().max(80.0);
    let style_sig = StyleSig::capture(ui.ctx(), avail_w, base_size, color, pal);
    let font_atlas = crate::grid_render_cache::FontAtlasId::current(ui.ctx());

    cache.use_seq = cache.use_seq.wrapping_add(1);
    let use_seq = cache.use_seq;
    let frame_seq = cache.frame_seq;
    let mut bytes_grew = false;

    if let Some(entry) = cache.entries.get_mut(&root_id) {
        entry.last_frame_seq = frame_seq;
        entry.last_use_seq = use_seq;
        let style_changed = entry.style_sig != Some(style_sig);
        if style_changed {
            entry.invalidate_all_layouts(style_sig, font_atlas.clone());
        } else if entry.font_atlas != font_atlas {
            entry.invalidate_all_galleys(font_atlas.clone());
        }

        if text.len() == entry.cached_text.len() && text == entry.cached_text {
            // 内容与样式完全一致时零解析、零重排
        } else if text.len() > entry.cached_text.len()
            && text.as_bytes().starts_with(entry.cached_text.as_bytes())
        {
            // 流式追加：优先对未闭合末尾代码块/表格做 O(delta) 增量行追加，
            // 仅在围栏闭合、断表或普通块变化时回退至尾部块重解析（已冻结前缀块零开销保留）
            let delta = &text[entry.cached_text.len()..];
            entry.cached_text.push_str(delta);
            cache.total_text_bytes += delta.len();
            bytes_grew = true;

            if !entry.try_append_open_tail(ui, pal, avail_w) {
                entry.open_tail = None;
                let base_byte = entry.finalized_end_byte;
                let parsed_tail = parse_blocks_spanned(&entry.cached_text[base_byte..]);
                let old_tail = std::mem::take(&mut entry.tail);
                let mut old_tail_iter = old_tail.into_iter();
                let mut promoting = true;
                let mut last_open_tail = None;

                for sb in parsed_tail {
                    let open_tail = sb.open_tail;
                    let prev = old_tail_iter.next();
                    let cb = match prev {
                        Some(prev_cb) if prev_cb.block == sb.block => prev_cb,
                        Some(prev_cb) => {
                            let prev_hint = prev_cb.prepared.map(|p| (prev_cb.block, p));
                            let prep = prepare_block(
                                ui,
                                &sb.block,
                                base_size,
                                color,
                                pal,
                                avail_w,
                                prev_hint,
                            );
                            CachedBlock::new(sb.block, Some(prep))
                        }
                        None => CachedBlock::new(sb.block, None),
                    };
                    if promoting && sb.finalized {
                        entry.finalized_end_byte = base_byte + sb.end_byte;
                        entry.finalized.push(cb);
                    } else {
                        promoting = false;
                        entry.tail.push(cb);
                        last_open_tail = open_tail.map(|c| c.offset_by(base_byte));
                    }
                }
                if entry.tail.len() == 1 {
                    entry.open_tail = last_open_tail;
                }
            }
        } else {
            // 内容被非追加修改或槽位复用：完整重解析该消息
            let old_len = entry.cached_text.len();
            cache.total_text_bytes = cache.total_text_bytes.saturating_sub(old_len) + text.len();
            bytes_grew = text.len() > old_len;
            entry.cached_text.clear();
            entry.cached_text.push_str(text);
            entry.style_sig = Some(style_sig);
            entry.font_atlas = font_atlas;
            entry.reparse_all_blocks();
        }
    } else {
        cache.total_text_bytes += text.len();
        cache.entries.insert(
            root_id,
            CachedMarkdownMessage::new(text, style_sig, font_atlas, frame_seq, use_seq),
        );
        bytes_grew = true;
    }

    if bytes_grew {
        cache.evict_if_needed(root_id);
    }

    let Some(entry) = cache.entries.get_mut(&root_id) else {
        return;
    };
    let total_blocks = entry.block_count();
    if total_blocks == 0 {
        return;
    }

    #[cfg(test)]
    let mut culled_blocks = 0usize;
    #[cfg(test)]
    let mut rendered_blocks = 0usize;

    ui.scope(|ui| {
        ui.set_max_width(avail_w);
        let spacing_y = 6.0_f32;
        ui.spacing_mut().item_spacing.y = spacing_y;
        let is_sizing = ui.is_sizing_pass();
        let fin_len = entry.finalized.len();

        for bi in 0..total_blocks {
            let cb = if bi < fin_len {
                &mut entry.finalized[bi]
            } else {
                &mut entry.tail[bi - fin_len]
            };

            let has_top_pad = bi > 0;
            if cb.measured_has_top_pad != has_top_pad {
                cb.measured_height = None;
                cb.measured_has_top_pad = has_top_pad;
            }

            // 块级视口裁剪：已测量高度且完全滚出可见裁切区的块仅占位，跳过绘制与字形排版
            if !is_sizing
                && let Some(cached_h) = cb.measured_height
            {
                let probe = Rect::from_min_size(ui.cursor().min, Vec2::new(avail_w, cached_h));
                if !ui.is_rect_visible(probe) {
                    ui.allocate_space(Vec2::new(avail_w, cached_h));
                    #[cfg(test)]
                    {
                        culled_blocks += 1;
                    }
                    continue;
                }
            }

            if cb.prepared.is_none() {
                cb.prepared = Some(prepare_block(
                    ui,
                    &cb.block,
                    base_size,
                    color,
                    pal,
                    avail_w,
                    None,
                ));
            }

            let y_before = ui.cursor().min.y;
            if let Some(prep) = cb.prepared.as_mut() {
                render_prepared_block(
                    ui,
                    root_id,
                    bi,
                    &cb.block,
                    prep,
                    base_size,
                    pal,
                    avail_w,
                    is_sizing,
                    selectable,
                );
            }
            let y_after = ui.cursor().min.y;
            let measured_h = (y_after - y_before - spacing_y).max(0.0);
            if measured_h > 0.0 && measured_h.is_finite() {
                cb.measured_height = Some(measured_h);
            }
            #[cfg(test)]
            {
                rendered_blocks += 1;
            }
        }
    });

    #[cfg(test)]
    {
        cache.last_frame_culled_blocks = culled_blocks;
        cache.last_frame_rendered_blocks = rendered_blocks;
    }
}

/// 在开放式 AI 对话画布上渲染完整 Markdown 内容（无持久缓存直出入口，支持单遍表格解析）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_markdown(
    ui: &mut egui::Ui,
    text: &str,
    base_size: f32,
    color: Color32,
    id_salt: impl std::hash::Hash,
    pal: ThemePalette,
) {
    let blocks = parse_blocks(text);
    if blocks.is_empty() {
        return;
    }
    let root_id = ui.make_persistent_id(id_salt);
    let avail_w = ui.available_width().max(80.0);

    ui.scope(|ui| {
        ui.set_max_width(avail_w);
        ui.spacing_mut().item_spacing.y = 6.0;
        let is_sizing = ui.is_sizing_pass();

        for (bi, block) in blocks.iter().enumerate() {
            let mut prepared = prepare_block(ui, block, base_size, color, pal, avail_w, None);
            render_prepared_block(
                ui,
                root_id,
                bi,
                block,
                &mut prepared,
                base_size,
                pal,
                avail_w,
                is_sizing,
                true,
            );
        }
    });
}

#[derive(Clone, Copy, Debug)]
struct MarkdownCodePalette {
    body_bg: Color32,
    header_bg: Color32,
    border: Color32,
    divider: Color32,
    lang_fg: Color32,
}

fn markdown_code_palette(pal: ThemePalette) -> MarkdownCodePalette {
    match pal.theme.resolve() {
        crate::theme::AppTheme::HighContrast => MarkdownCodePalette {
            body_bg: pal.grid_bg,
            header_bg: pal.header_bg,
            border: pal.card_border,
            divider: pal.card_border,
            lang_fg: pal.text_weak,
        },
        crate::theme::AppTheme::Dark => MarkdownCodePalette {
            body_bg: pal.page_bg.lerp_to_gamma(pal.surface_subtle(), 0.55),
            header_bg: pal.card_bg.lerp_to_gamma(pal.hover, 0.42),
            border: pal.card_border,
            divider: pal.chrome_separator(),
            lang_fg: pal.text_weak,
        },
        crate::theme::AppTheme::EyeCare => MarkdownCodePalette {
            body_bg: pal.surface_subtle(),
            header_bg: pal.surface_subtle().lerp_to_gamma(pal.hover, 0.55),
            border: pal.card_border,
            divider: pal.chrome_separator(),
            lang_fg: pal.text_weak,
        },
        crate::theme::AppTheme::Light | crate::theme::AppTheme::System => MarkdownCodePalette {
            body_bg: pal.surface_subtle(),
            header_bg: pal.surface_subtle().lerp_to_gamma(pal.hover, 0.62),
            border: pal.card_border,
            divider: pal.chrome_separator(),
            lang_fg: pal.text_weak,
        },
    }
}

#[derive(Clone, Copy, Debug)]
struct MarkdownTablePalette {
    body_bg: Color32,
    meta_bg: Color32,
    header_bg: Color32,
    zebra_bg: Color32,
    border: Color32,
    header_divider: Color32,
    row_divider: Color32,
}

fn markdown_table_palette(pal: ThemePalette) -> MarkdownTablePalette {
    match pal.theme.resolve() {
        crate::theme::AppTheme::HighContrast => MarkdownTablePalette {
            body_bg: pal.dialog_bg,
            meta_bg: pal.surface_subtle(),
            header_bg: pal.header_bg,
            zebra_bg: pal.surface_subtle(),
            border: pal.card_border,
            header_divider: pal.card_border,
            row_divider: pal.grid_line,
        },
        crate::theme::AppTheme::Dark => MarkdownTablePalette {
            body_bg: pal.dialog_bg,
            meta_bg: pal.surface_subtle(),
            header_bg: pal.card_bg.lerp_to_gamma(pal.accent_tint, 0.45),
            zebra_bg: pal.dialog_bg.lerp_to_gamma(pal.hover, 0.34),
            border: pal.card_border,
            header_divider: pal.card_border,
            row_divider: pal.chrome_separator(),
        },
        crate::theme::AppTheme::EyeCare => MarkdownTablePalette {
            body_bg: pal.dialog_bg,
            meta_bg: pal.surface_subtle(),
            header_bg: pal.surface_subtle().lerp_to_gamma(pal.accent_tint, 0.42),
            zebra_bg: pal.dialog_bg.lerp_to_gamma(pal.hover, 0.30),
            border: pal.card_border,
            header_divider: pal.card_border,
            row_divider: pal.chrome_separator(),
        },
        crate::theme::AppTheme::Light | crate::theme::AppTheme::System => MarkdownTablePalette {
            body_bg: pal.dialog_bg,
            meta_bg: pal.surface_subtle(),
            header_bg: pal.surface_subtle().lerp_to_gamma(pal.accent_tint, 0.44),
            zebra_bg: pal.dialog_bg.lerp_to_gamma(pal.surface_subtle(), 0.78),
            border: pal.card_border,
            header_divider: pal.card_border,
            row_divider: pal.chrome_separator(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn render_code_block_prepared(
    ui: &mut egui::Ui,
    block_id: egui::Id,
    lang: &str,
    code: &str,
    prep: &mut PreparedCodeBlock,
    pal: ThemePalette,
    avail_w: f32,
    selectable: bool,
) {
    let copied_id = block_id.with("copied_until");
    let now = ui.ctx().input(|i| i.time);
    let copied_until = ui.ctx().data(|d| d.get_temp::<f64>(copied_id).unwrap_or(0.0));
    let show_copied = copied_until > now;
    if show_copied && !crate::debug_flags::shot() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(180));
    }
    let cp = markdown_code_palette(pal);
    let card_r = ui_kit::SURFACE_RADIUS_CARD;

    egui::Frame::NONE
        .fill(cp.body_bg)
        .stroke(Stroke::new(1.0_f32, cp.border))
        .corner_radius(card_r)
        .inner_margin(egui::Margin::ZERO)
        .show(ui, |ui| {
            ui.set_width((avail_w - 2.0).max(60.0));
            ui.spacing_mut().item_spacing = Vec2::ZERO;

            // 顶部独立分层标题条：清晰底色区分语言栏与代码体 + 一键复制胶囊按钮
            let hdr_w = ui.available_width();
            let (hdr_r, hdr_resp) =
                ui.allocate_exact_size(Vec2::new(hdr_w, 26.0), Sense::hover());
            let top_r = card_r.saturating_sub(1);
            ui.painter().rect_filled(
                hdr_r,
                egui::CornerRadius {
                    nw: top_r,
                    ne: top_r,
                    sw: 0,
                    se: 0,
                },
                cp.header_bg,
            );
            let lang_lbl = if lang.is_empty() {
                crate::i18n::pick("代码 / 公式", "Code / Formula")
            } else {
                lang
            };
            let copy_lbl = if show_copied {
                crate::i18n::pick("已复制", "Copied")
            } else {
                crate::i18n::pick("复制", "Copy")
            };
            let copy_w = if show_copied {
                if crate::i18n::is_en() { 60.0 } else { 54.0 }
            } else if crate::i18n::is_en() {
                44.0
            } else {
                38.0
            };
            let lang_galley = if show_copied {
                std::sync::Arc::clone(prep.lang_galley_copied.get_or_insert_with(|| {
                    record_galley_build();
                    ui.painter().layout_job(prep.lang_job_copied.clone())
                }))
            } else {
                std::sync::Arc::clone(prep.lang_galley_normal.get_or_insert_with(|| {
                    record_galley_build();
                    ui.painter().layout_job(prep.lang_job_normal.clone())
                }))
            };
            let lang_elided = lang_galley.elided;
            let lang_pos = Align2::LEFT_CENTER
                .anchor_size(
                    egui::pos2(hdr_r.left() + 10.0, hdr_r.center().y),
                    lang_galley.size(),
                )
                .min;
            let lang_clip = Rect::from_min_max(
                hdr_r.min,
                egui::pos2((hdr_r.right() - copy_w - 10.0).max(hdr_r.left()), hdr_r.bottom()),
            );
            ui.painter_at(lang_clip.intersect(ui.clip_rect()))
                .galley(lang_pos, lang_galley, cp.lang_fg);
            if lang_elided {
                hdr_resp.on_hover_text(lang_lbl);
            }
            let copy_rect = Rect::from_min_size(
                egui::pos2(hdr_r.right() - copy_w - 6.0, hdr_r.top() + 4.0),
                Vec2::new(copy_w, 18.0),
            );
            let copy_resp = ui.interact(copy_rect, block_id.with("copy_btn"), Sense::click());
            let hover_t = crate::ui_kit::anim_hover(
                ui.ctx(),
                block_id.with("copy_hover"),
                copy_resp.hovered(),
            );
            let (bg, border_col) = if show_copied {
                (pal.accent_tint, pal.accent_border())
            } else {
                (
                    crate::ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t),
                    crate::ui_kit::lerp_color(Color32::TRANSPARENT, cp.border, hover_t),
                )
            };
            if bg != Color32::TRANSPARENT || border_col != Color32::TRANSPARENT {
                ui.painter().rect(
                    copy_rect,
                    4.0,
                    bg,
                    if border_col != Color32::TRANSPARENT {
                        Stroke::new(1.0_f32, border_col)
                    } else {
                        Stroke::NONE
                    },
                    egui::StrokeKind::Inside,
                );
            }
            ui.painter().text(
                copy_rect.center(),
                Align2::CENTER_CENTER,
                copy_lbl,
                FontId::proportional(11.0),
                if show_copied {
                    pal.accent
                } else if copy_resp.hovered() {
                    pal.text
                } else {
                    pal.text_weak
                },
            );
            if copy_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if copy_resp.clicked() {
                ui.ctx().copy_text(code.to_owned());
                ui.ctx().data_mut(|d| d.insert_temp(copied_id, now + 1.5));
            }
            ui.painter().line_segment(
                [
                    egui::pos2(hdr_r.left(), hdr_r.bottom()),
                    egui::pos2(hdr_r.right(), hdr_r.bottom()),
                ],
                Stroke::new(1.0_f32, cp.divider),
            );

            // 等宽代码区（双向滚动，限高 260px 防长代码撑爆对话流）
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    egui::ScrollArea::both()
                        .id_salt(block_id.with("scroll"))
                        .max_height(260.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                for chunk in &mut prep.chunks {
                                    let code_galley = std::sync::Arc::clone(
                                        chunk.galley.get_or_insert_with(|| {
                                            record_galley_build();
                                            ui.fonts(|f| f.layout_job(chunk.job.clone()))
                                        }),
                                    );
                                    ui.add(egui::Label::new(code_galley).selectable(selectable));
                                }
                            });
                        });
                });
        });
}

fn prepared_table_to_tsv(table: &PreparedTable) -> String {
    let clean_cell = |s: &str| -> String { s.replace(['\t', '\r', '\n'], " ").trim().to_owned() };
    let mut lines = Vec::with_capacity(table.body_rows.len() + 1);
    lines.push(
        table
            .header_cells
            .iter()
            .map(|c| clean_cell(&c.inline.job.text))
            .collect::<Vec<_>>()
            .join("\t"),
    );
    for row in &table.body_rows {
        lines.push(
            row.iter()
                .map(|c| clean_cell(&c.inline.job.text))
                .collect::<Vec<_>>()
                .join("\t"),
        );
    }
    lines.join("\n")
}

fn render_table_prepared(
    ui: &mut egui::Ui,
    table_id: egui::Id,
    alignments: &[TableAlign],
    prep: &mut PreparedTable,
    pal: ThemePalette,
    is_sizing: bool,
    selectable: bool,
) {
    let inner_w = prep.inner_w;
    let table_w = prep.table_w;

    let copied_id = table_id.with("tsv_copied_until");
    let now = ui.ctx().input(|i| i.time);
    let copied_until = ui.ctx().data(|d| d.get_temp::<f64>(copied_id).unwrap_or(0.0));
    let show_copied = copied_until > now;
    if show_copied && !crate::debug_flags::shot() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(180));
    }

    let tp = markdown_table_palette(pal);
    let card_r = ui_kit::SURFACE_RADIUS_CARD;
    let top_r = card_r.saturating_sub(1);

    egui::Frame::NONE
        .fill(tp.body_bg)
        .stroke(Stroke::new(1.0_f32, tp.border))
        .corner_radius(card_r)
        .inner_margin(egui::Margin::ZERO)
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing = Vec2::ZERO;

            // 顶部紧凑工具条（与代码块标题条高度 26px 统一 + 截断元数据 + 一键「复制 TSV」直贴表格）
            let (bar_r, _) = ui.allocate_exact_size(Vec2::new(inner_w, 26.0), Sense::hover());
            ui.painter().rect_filled(
                bar_r,
                egui::CornerRadius {
                    nw: top_r,
                    ne: top_r,
                    sw: 0,
                    se: 0,
                },
                tp.meta_bg,
            );
            let copy_lbl = if show_copied {
                crate::i18n::pick("已复制", "Copied")
            } else {
                crate::i18n::pick("复制 TSV", "Copy TSV")
            };
            let copy_w = if crate::i18n::is_en() { 64.0_f32 } else { 54.0_f32 };
            let copy_rect = Rect::from_min_size(
                egui::pos2(bar_r.right() - copy_w - 5.0, bar_r.top() + 4.0),
                Vec2::new(copy_w, 18.0),
            );
            let meta_g = std::sync::Arc::clone(prep.meta_galley.get_or_insert_with(|| {
                record_galley_build();
                ui.painter().layout_job(prep.meta_job.clone())
            }));
            let meta_pos = Align2::LEFT_CENTER
                .anchor_size(egui::pos2(bar_r.left() + 8.0, bar_r.center().y), meta_g.size())
                .min;
            ui.painter().galley(meta_pos, meta_g, pal.text_weak);
            let copy_resp = ui.interact(copy_rect, table_id.with("copy_tsv"), Sense::click());
            let hover_t = crate::ui_kit::anim_hover(
                ui.ctx(),
                table_id.with("tsv_hover"),
                copy_resp.hovered(),
            );
            let (bg, border_col) = if show_copied {
                (pal.accent_tint, pal.accent_border())
            } else {
                (
                    crate::ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t),
                    crate::ui_kit::lerp_color(Color32::TRANSPARENT, tp.border, hover_t),
                )
            };
            if bg != Color32::TRANSPARENT || border_col != Color32::TRANSPARENT {
                ui.painter().rect(
                    copy_rect,
                    4.0,
                    bg,
                    if border_col != Color32::TRANSPARENT {
                        Stroke::new(1.0_f32, border_col)
                    } else {
                        Stroke::NONE
                    },
                    egui::StrokeKind::Inside,
                );
            }
            ui.painter().text(
                copy_rect.center(),
                Align2::CENTER_CENTER,
                copy_lbl,
                FontId::proportional(11.0),
                if show_copied {
                    pal.accent
                } else if copy_resp.hovered() {
                    pal.text
                } else {
                    pal.text_weak
                },
            );
            if copy_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if copy_resp
                .on_hover_text(crate::i18n::pick(
                    "以制表符分隔格式复制整张表，可直接粘贴进 CELLAN 单元格",
                    "Copy table as TSV to paste directly into CELLAN cells",
                ))
                .clicked()
            {
                ui.ctx().copy_text(prepared_table_to_tsv(prep));
                ui.ctx().data_mut(|d| d.insert_temp(copied_id, now + 1.5));
            }
            ui.painter().line_segment(
                [
                    egui::pos2(bar_r.left(), bar_r.bottom()),
                    egui::pos2(bar_r.right(), bar_r.bottom()),
                ],
                Stroke::new(1.0_f32, tp.row_divider),
            );

            egui::ScrollArea::horizontal()
                .id_salt(table_id.with("hscroll"))
                .max_width(inner_w)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_width(table_w);
                    ui.spacing_mut().item_spacing = Vec2::ZERO;

                    // 表头行（柔和主题调色底纹 + 清晰底部表头分割线，支持 **粗体** / `代码` / 链接）
                    egui::Frame::NONE
                        .fill(tp.header_bg)
                        .inner_margin(egui::Margin::symmetric(0, 4))
                        .show(ui, |ui| {
                            ui.set_width(table_w);
                            paint_prepared_table_row(
                                ui,
                                &mut prep.header_cells,
                                alignments,
                                &prep.col_ws,
                                selectable,
                            );
                        });

                    // 数据行（首行采用表头加强分割线，隔行柔和斑马底纹；支持按行垂直视口裁剪）
                    for (ri, row) in prep.body_rows.iter_mut().enumerate() {
                        if !is_sizing
                            && let Some(cached_h) =
                                prep.row_heights.get(ri).copied().flatten()
                        {
                            let probe =
                                Rect::from_min_size(ui.cursor().min, Vec2::new(table_w, cached_h));
                            if !ui.is_rect_visible(probe) {
                                ui.allocate_space(Vec2::new(table_w, cached_h));
                                continue;
                            }
                        }

                        let row_y0 = ui.cursor().min.y;
                        let (sep_r, _) =
                            ui.allocate_exact_size(Vec2::new(table_w, 1.0), Sense::hover());
                        let div_col = if ri == 0 {
                            tp.header_divider
                        } else {
                            tp.row_divider
                        };
                        ui.painter().rect_filled(sep_r, 0.0, div_col);
                        let mut row_frame =
                            egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 4));
                        if ri % 2 == 1 {
                            row_frame = row_frame.fill(tp.zebra_bg);
                        }
                        row_frame.show(ui, |ui| {
                            ui.set_width(table_w);
                            paint_prepared_table_row(
                                ui,
                                row,
                                alignments,
                                &prep.col_ws,
                                selectable,
                            );
                        });
                        let row_h = (ui.cursor().min.y - row_y0).max(0.0);
                        if row_h > 0.0 && row_h.is_finite() && ri < prep.row_heights.len() {
                            prep.row_heights[ri] = Some(row_h);
                        }
                    }
                });
        });
}

fn paint_prepared_table_row(
    ui: &mut egui::Ui,
    cells: &mut [PreparedTableCell],
    alignments: &[TableAlign],
    col_ws: &[f32],
    selectable: bool,
) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (ci, &cw) in col_ws.iter().enumerate() {
            let align = alignments.get(ci).copied().unwrap_or(TableAlign::Left);
            let layout_align = table_align_to_egui(align);
            ui.allocate_ui_with_layout(
                Vec2::new(cw, 0.0),
                egui::Layout::top_down(layout_align),
                |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(8, 0))
                        .show(ui, |ui| {
                            if let Some(cell) = cells.get_mut(ci) {
                                render_prepared_inline(ui, &mut cell.inline, "md_link_tip", selectable);
                            }
                        });
                },
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{AppTheme, palette_for};

    #[test]
    fn parses_headings_lists_code_tables_quotes_rules_and_excel_errors() {
        let md = "\
# 主标题
## 部门摘要
### 详细说明

普通段落含 `#REF!` 与 #DIV/0! 误差值，以及 **加粗**、*斜体*、`=SUM(B2:B20)` 和 [帮助](https://example.com)。

- 第一项：检查 `Sheet1!A1`
- 第二项：确认公式 B2*C2*1.13 不误斜体

1. 先读取概览
2. 再写入结果

```excel
=IF(C2=0, 0, (C2-D2)/C2)
```

| 部门 | 营收 | 状态 |
| :--- | ---: | :---: |
| 华东区 | 482.0 | 达标 |
| 西北区 | 154.0 | **预警** |

> 提示：所有写入均支持一键撤销。

---
";
        let blocks = parse_blocks(md);
        assert_eq!(
            blocks[0],
            MdBlock::Heading {
                level: 1,
                text: "主标题".into()
            }
        );
        assert_eq!(
            blocks[1],
            MdBlock::Heading {
                level: 2,
                text: "部门摘要".into()
            }
        );
        assert_eq!(
            blocks[2],
            MdBlock::Heading {
                level: 3,
                text: "详细说明".into()
            }
        );
        assert!(matches!(&blocks[3], MdBlock::Paragraph(p) if p.contains("#DIV/0!")));
        assert!(matches!(&blocks[4], MdBlock::BulletList(items) if items.len() == 2));
        assert!(matches!(&blocks[5], MdBlock::OrderedList(items) if items.len() == 2 && items[0].0 == "1."));
        assert_eq!(
            blocks[6],
            MdBlock::CodeBlock {
                lang: "excel".into(),
                code: "=IF(C2=0, 0, (C2-D2)/C2)".into(),
                closed: true,
            }
        );
        match &blocks[7] {
            MdBlock::Table {
                headers,
                alignments,
                rows,
            } => {
                assert_eq!(headers, &["部门", "营收", "状态"]);
                assert_eq!(
                    alignments,
                    &[TableAlign::Left, TableAlign::Right, TableAlign::Center]
                );
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[1][2], "**预警**");
            }
            other => panic!("expected Table, got {other:?}"),
        }
        assert_eq!(
            blocks[8],
            MdBlock::Blockquote(vec!["提示：所有写入均支持一键撤销。".into()])
        );
        assert_eq!(blocks[9], MdBlock::Rule);
    }

    #[test]
    fn parses_inline_spans_and_handles_unclosed_streaming_tokens_safely() {
        let spans = parse_inlines(
            "合计 **¥1,280**，*华东* 公式 `=SUM(B2:B20)`，链接 [文档](https://cellan.local)，算式 B2*C2*2",
        );
        assert!(spans.contains(&InlineSpan::Bold("¥1,280".into())));
        assert!(spans.contains(&InlineSpan::Italic("华东".into())));
        assert!(spans.contains(&InlineSpan::Code("=SUM(B2:B20)".into())));
        assert!(spans.contains(&InlineSpan::Link {
            label: "文档".into(),
            url: "https://cellan.local".into()
        }));
        assert!(
            spans
                .iter()
                .any(|s| matches!(s, InlineSpan::Text(t) if t.contains("B2*C2*2"))),
            "单元格乘法不应被误解析为斜体: {spans:?}"
        );

        // 流式未闭合语法不能 panic 且必须保留已收到的文本
        let partial_inline = parse_inlines("正在输出 **未闭合加粗 与 `=SUM(A1:A");
        let joined: String = partial_inline
            .iter()
            .map(|s| match s {
                InlineSpan::Text(t)
                | InlineSpan::Bold(t)
                | InlineSpan::Italic(t)
                | InlineSpan::Strike(t)
                | InlineSpan::Code(t)
                | InlineSpan::Link { label: t, .. } => t.as_str(),
            })
            .collect();
        assert!(joined.contains("未闭合加粗"), "{joined}");
        assert!(joined.contains("=SUM(A1:A"), "{joined}");

        let partial_fence = parse_blocks("```excel\n=SUM(B2:B20)");
        assert_eq!(
            partial_fence,
            vec![MdBlock::CodeBlock {
                lang: "excel".into(),
                code: "=SUM(B2:B20)".into(),
                closed: false,
            }]
        );
    }

    #[test]
    fn markdown_renderer_renders_cleanly_across_all_themes_without_overflow() {
        let md = "\
## Q1 汇总

- 营收使用 `=SUM(C2:C5)`，共 **1,280 万**
- 毛利率 *31.4%*

```excel
=IF(C2=0, 0, (C2-D2)/C2)
```

| 部门 | 营收 | 状态 |
| :--- | ---: | :---: |
| 华东区 | 482.0 | 达标 |

> 支持一键撤销

---
";
        let ctx = egui::Context::default();
        for theme in AppTheme::ALL {
            let pal = palette_for(theme);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(360.0, 600.0))),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(340.0);
                    render_markdown(ui, md, 13.0, pal.text, ("md_test", theme as u8), pal);
                    assert!(
                        ui.min_rect().width() <= 346.0,
                        "{theme:?} markdown overflowed width: {}",
                        ui.min_rect().width()
                    );
                });
            });
            assert!(!out.shapes.is_empty(), "{theme:?} should emit shapes");
        }
    }

    #[test]
    fn inline_code_has_no_thin_spaces_and_safe_links_and_tsv_work() {
        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let (job, links) = build_inline_job_with_links(
                ctx,
                "使用 `=SUM(B2:B20)` 查看 [官网](https://example.com) 或 [伪链接](javascript:alert(1))",
                13.0,
                pal.text,
                pal,
                320.0,
                false,
            );
            assert!(
                !job.text.contains('\u{2009}'),
                "inline code must not inject U+2009 thin spaces: {:?}",
                job.text
            );
            assert!(job.text.contains("=SUM(B2:B20)"), "{:?}", job.text);
            assert_eq!(links.len(), 1, "only safe http(s) links should be clickable");
            assert_eq!(links[0].2, "https://example.com");
        });
        assert!(!is_safe_http_url("javascript:alert(1)"));
        assert!(!is_safe_http_url("file:///C:/Windows"));
        assert!(is_safe_http_url("https://example.com/docs"));

        let tsv = table_to_tsv(
            &["**部门**".into(), "`公式`".into()],
            &[vec!["华东区".into(), "`=SUM(B2:B5)`".into()]],
        );
        assert_eq!(tsv, "部门\t公式\n华东区\t=SUM(B2:B5)");
    }

    #[test]
    fn wide_markdown_table_scrolls_horizontally_without_overflowing_container() {
        let md = "\
| 列1 | 列2 | 列3 | 列4 | 列5 | 列6 | 列7 | 列8 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 华东区 | 100 | 200 | 300 | 400 | 500 | 600 | 700 |
";
        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(360.0, 600.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown(ui, md, 13.0, pal.text, "wide_tbl_test", pal);
                assert!(
                    ui.min_rect().width() <= 346.0,
                    "wide table overflowed container width: {}",
                    ui.min_rect().width()
                );
            });
        });
    }

    #[test]
    fn markdown_table_and_code_palettes_have_distinct_surfaces_and_wcag_contrast_across_all_themes() {
        let rel_lum = |c: Color32| -> f64 {
            let ch = |v: u8| {
                let s = v as f64 / 255.0;
                if s <= 0.03928 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
        };
        let contrast = |a: Color32, b: Color32| -> f64 {
            let (la, lb) = (rel_lum(a), rel_lum(b));
            (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
        };

        for theme in AppTheme::ALL {
            let pal = palette_for(theme);
            let tp = markdown_table_palette(pal);
            let cp = markdown_code_palette(pal);
            assert_ne!(tp.header_bg, tp.body_bg, "{theme:?} table header should be distinct from body");
            assert_ne!(tp.zebra_bg, tp.body_bg, "{theme:?} table zebra row should be distinct from body");
            assert_ne!(cp.header_bg, cp.body_bg, "{theme:?} code header should be distinct from body");
            assert!(
                contrast(pal.text, tp.header_bg) >= 7.0,
                "{theme:?} table header text contrast too low"
            );
            assert!(
                contrast(pal.text, tp.zebra_bg) >= 7.0,
                "{theme:?} table zebra text contrast too low"
            );
            assert!(
                contrast(pal.text, cp.body_bg) >= 7.0,
                "{theme:?} code block body text contrast too low"
            );
            assert!(
                contrast(cp.lang_fg, cp.header_bg) >= 4.5,
                "{theme:?} code header label contrast too low"
            );
        }
    }

    fn collect_shape_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                egui::epaint::Shape::Vec(inner) => collect_shape_texts(inner, out),
                _ => {}
            }
        }
    }

    fn collect_output_texts(out: &egui::FullOutput) -> Vec<String> {
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_shape_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        texts
    }

    #[test]
    fn cached_completed_message_does_zero_reparse_or_layout_job_rebuilds_across_frames() {
        let md = "\
# Q1 财务分析总览

## 关键发现与 [指标文档](https://example.com/metrics)

本月营收 **¥1,280 万**，同比增长 *18.4%*，剔除 ~~异常项~~ 后使用 `=SUM(C2:C50)` 校验无误。

- 华东区达成率 **112%**（`Sheet1!C2`）
- 华南区保持稳健增长

1. 先核对明细表
2. 再生成汇总报表

```excel
=IF(C2=0, 0, (C2-D2)/C2)
```

| 部门 | 营收 | 毛利率 | 链接 |
| :--- | ---: | ---: | :---: |
| 华东区 | 482.0 | **36.2%** | [明细](https://example.com/east) |
| 西北区 | 154.0 | `21.8%` | [明细](https://example.com/nw) |

> 所有改动均支持一键撤销。

---
";
        let ctx_cached = egui::Context::default();
        let ctx_uncached = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 1400.0))),
            ..Default::default()
        };

        let mut uncached_h = 0.0_f32;
        let out_uncached = ctx_uncached.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                let y0 = ui.cursor().min.y;
                render_markdown(ui, md, 13.0, pal.text, ("msg", 0usize), pal);
                uncached_h = ui.cursor().min.y - y0;
            });
        });

        let mut cache = MarkdownRenderCache::default();
        reset_test_perf_counters();
        let mut cached_h_f1 = 0.0_f32;
        let out_f1 = ctx_cached.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                let y0 = ui.cursor().min.y;
                render_markdown_cached(ui, &mut cache, md, 13.0, pal.text, ("msg", 0usize), pal);
                cached_h_f1 = ui.cursor().min.y - y0;
            });
        });
        let f1_stats = read_test_perf_counters();
        assert_eq!(f1_stats.parse_blocks_calls, 1, "frame 1 should parse blocks once");
        assert!(f1_stats.parse_inlines_calls > 0);
        assert!(f1_stats.layout_job_builds > 0);
        assert!(
            (cached_h_f1 - uncached_h).abs() < 0.01,
            "cached height {cached_h_f1} must match uncached height {uncached_h}"
        );
        assert_eq!(collect_output_texts(&out_f1), collect_output_texts(&out_uncached));

        // 连续 8 帧（模拟 20-60 FPS 刷新）内容不变：必须 0 解析、0 行内解析、0 LayoutJob 重建
        reset_test_perf_counters();
        for _ in 0..8 {
            let mut h = 0.0_f32;
            let out_fn = ctx_cached.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(340.0);
                    let y0 = ui.cursor().min.y;
                    render_markdown_cached(
                        ui,
                        &mut cache,
                        md,
                        13.0,
                        pal.text,
                        ("msg", 0usize),
                        pal,
                    );
                    h = ui.cursor().min.y - y0;
                });
            });
            assert!((h - uncached_h).abs() < 0.01);
            assert_eq!(collect_output_texts(&out_fn), collect_output_texts(&out_uncached));
        }
        let repeat_stats = read_test_perf_counters();
        assert_eq!(
            repeat_stats,
            TestPerfCounters::default(),
            "repeated frames on unchanged markdown must do ZERO parse_blocks/parse_inlines/LayoutJob rebuilds: {repeat_stats:?}"
        );
    }

    #[test]
    fn streaming_append_matches_full_parse_at_every_char_and_only_reparses_trailing_block() {
        // Part A: 逐字符流式推进，涵盖所有 8 类块与跨行前瞻边界（无空行段落接表格、表格后接含竖线行、未闭合围栏、CRLF）
        let tricky_stream = "\
# 流式标题\r\n\
第一段普通文字\n\
| 列A | 列B |\n\
| --- | ---: |\n\
行1 | 100\n\
无竖线转段落行\n\
> 引用第一行\n\
> 引用第二行\n\
\n\
- 列表一\n\
  续行说明\n\
- 列表二\n\
\n\
1. 步骤一\n\
2. 步骤二\n\
\n\
```rust\n\
let x = 1;\n\
```not_a_close_fence\n\
```\n\
---\n\
收尾段落 **加粗** 与 `=SUM(A1:A5)`";

        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(380.0, 900.0))),
            ..Default::default()
        };
        let mut fuzz_cache = MarkdownRenderCache::default();
        let mut prefix = String::new();
        for ch in tricky_stream.chars() {
            prefix.push(ch);
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(340.0);
                    render_markdown_cached(
                        ui,
                        &mut fuzz_cache,
                        &prefix,
                        13.0,
                        pal.text,
                        "stream_fuzz",
                        pal,
                    );
                });
            });
            let entry = fuzz_cache
                .entries
                .values()
                .next()
                .expect("stream_fuzz entry should exist");
            let cached_blocks: Vec<MdBlock> = entry
                .finalized
                .iter()
                .chain(entry.tail.iter())
                .map(|b| b.block.clone())
                .collect();
            let full_blocks = parse_blocks(&prefix);
            assert_eq!(
                cached_blocks, full_blocks,
                "incremental blocks diverged from full parse at prefix={prefix:?}"
            );
        }

        // Part B: 已冻结前缀块绝不重解析；流式 token 仅重解析末尾活跃块
        let frozen_prefix = "\
# 章节标题

第一段已完成正文，包含 **粗体** 和 `=SUM(A1:A10)`。

```excel
=SUM(B2:B20)
```

| 指标 | 数值 |
| --- | ---: |
| 营收 | 100 |

> 已完成的引用块。

";
        let mut stream_text = format!("{frozen_prefix}正在流式输出");
        let mut cache = MarkdownRenderCache::default();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown_cached(
                    ui,
                    &mut cache,
                    &stream_text,
                    13.0,
                    pal.text,
                    "stream_perf",
                    pal,
                );
            });
        });
        let entry = cache.entries.values().next().unwrap();
        assert_eq!(entry.finalized.len(), 5, "all 5 prefix blocks should be finalized");
        assert_eq!(entry.tail.len(), 1, "only trailing paragraph should remain active");

        // 模拟 50ms 动画刷新但无新 token：0 重解析
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown_cached(
                    ui,
                    &mut cache,
                    &stream_text,
                    13.0,
                    pal.text,
                    "stream_perf",
                    pal,
                );
            });
        });
        assert_eq!(read_test_perf_counters(), TestPerfCounters::default());

        // 连续追加 8 段 token 到末尾段落：每次仅解析 1 个末尾块、1 次 parse_inlines、1 次 LayoutJob
        for tok in ["，第一句", "，第二句", "，包含 ", "**加粗", "数值**", " 与 ", "`=A1`", "。"] {
            stream_text.push_str(tok);
            reset_test_perf_counters();
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(340.0);
                    render_markdown_cached(
                        ui,
                        &mut cache,
                        &stream_text,
                        13.0,
                        pal.text,
                        "stream_perf",
                        pal,
                    );
                });
            });
            let c = read_test_perf_counters();
            assert_eq!(c.parse_blocks_calls, 1, "token={tok:?}");
            assert_eq!(c.parsed_blocks_total, 1, "must only parse 1 trailing block, got {c:?}");
            assert_eq!(c.parse_inlines_calls, 1, "must only parse inlines for trailing paragraph, got {c:?}");
            assert_eq!(c.layout_job_builds, 1, "must only rebuild 1 LayoutJob, got {c:?}");
        }

        // Part C: 末尾列表与表格增量追加时，已存在的条目/表头与前序行零重复 parse_inlines
        let mut list_text = format!("{frozen_prefix}- 项目一\n- 项目二\n- 项目三\n");
        let mut list_cache = MarkdownRenderCache::default();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown_cached(
                    ui,
                    &mut list_cache,
                    &list_text,
                    13.0,
                    pal.text,
                    "stream_list",
                    pal,
                );
            });
        });
        list_text.push_str("- 项目四");
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown_cached(
                    ui,
                    &mut list_cache,
                    &list_text,
                    13.0,
                    pal.text,
                    "stream_list",
                    pal,
                );
            });
        });
        let lc = read_test_perf_counters();
        assert_eq!(lc.parsed_blocks_total, 1);
        assert_eq!(
            lc.parse_inlines_calls, 1,
            "appending 4th bullet item should only parse inlines for the 1 new item: {lc:?}"
        );

        let mut tbl_text = "\
| 部门 | 营收 | 状态 |
| :--- | ---: | :---: |
| 华东 | 482 | 达标 |
| 华南 | 396 | 达标 |
"
        .to_string();
        let mut tbl_cache = MarkdownRenderCache::default();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown_cached(
                    ui,
                    &mut tbl_cache,
                    &tbl_text,
                    13.0,
                    pal.text,
                    "stream_tbl",
                    pal,
                );
            });
        });
        tbl_text.push_str("| 西北 | 154 | **预警** |\n");
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown_cached(
                    ui,
                    &mut tbl_cache,
                    &tbl_text,
                    13.0,
                    pal.text,
                    "stream_tbl",
                    pal,
                );
            });
        });
        let tc = read_test_perf_counters();
        assert_eq!(
            tc.parsed_blocks_total, 0,
            "incremental open-table row append must not reparse the whole table block: {tc:?}"
        );
        assert_eq!(
            tc.parse_inlines_calls, 3,
            "appending 1 row of 3 cols should only call parse_inlines 3 times (reusing header + 2 prior rows): {tc:?}"
        );
    }

    #[test]
    fn markdown_table_parses_inlines_once_per_cell_and_caches_cleanly() {
        let md = "\
| **部门** | `公式` | 营收 | 备注 |
| :--- | :--- | ---: | :---: |
| 华东区 | `=SUM(B2:B5)` | **482.0** | [详情](https://example.com/1) |
| 华南区 | `=SUM(B6:B9)` | 396.5 | *正常* |
| 西北区 | `=SUM(B10:B12)` | ~~154.0~~ | **复核** |
| 华北区 | `=SUM(B13:B15)` | 288.0 | 达标 |
| 西南区 | `=SUM(B16:B18)` | 210.0 | 达标 |
";
        // 4 表头 + 5×4 数据格 = 24 个单元格，每格仅允许调用 1 次 parse_inlines（严禁双遍解析）
        let expected_cells = 4 + 5 * 4;
        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 600.0))),
            ..Default::default()
        };

        // 1) 无缓存入口也必须单遍 parse_inlines
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown(ui, md, 13.0, pal.text, "tbl_uncached", pal);
            });
        });
        let uncached_stats = read_test_perf_counters();
        assert_eq!(
            uncached_stats.parse_inlines_calls, expected_cells,
            "uncached table must call parse_inlines ONCE per cell (expected {expected_cells}, got {:?})",
            uncached_stats
        );

        // 2) 缓存入口：首帧 24 次 parse_inlines，后续帧全部 0 次
        let mut cache = MarkdownRenderCache::default();
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(340.0);
                render_markdown_cached(ui, &mut cache, md, 13.0, pal.text, "tbl_cached", pal);
            });
        });
        let f1 = read_test_perf_counters();
        assert_eq!(f1.parse_blocks_calls, 1);
        assert_eq!(f1.parse_inlines_calls, expected_cells);

        reset_test_perf_counters();
        for _ in 0..5 {
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(340.0);
                    render_markdown_cached(ui, &mut cache, md, 13.0, pal.text, "tbl_cached", pal);
                });
            });
        }
        assert_eq!(
            read_test_perf_counters(),
            TestPerfCounters::default(),
            "cached table must not re-parse or rebuild LayoutJobs on subsequent frames"
        );

        // 3) prepared_table_to_tsv 与 table_to_tsv 结果完全一致且零 parse_inlines
        let entry = cache.entries.values().next().unwrap();
        let block = &entry.tail[0];
        let MdBlock::Table { headers, rows, .. } = &block.block else {
            panic!("expected table block");
        };
        let Some(PreparedBlock::Table(prep)) = &block.prepared else {
            panic!("expected prepared table");
        };
        let expected_tsv = table_to_tsv(headers, rows);
        reset_test_perf_counters();
        let cached_tsv = prepared_table_to_tsv(prep);
        assert_eq!(cached_tsv, expected_tsv);
        assert_eq!(read_test_perf_counters().parse_inlines_calls, 0);
    }

    #[test]
    fn invalidation_on_width_theme_dark_mode_and_same_length_mutation_matches_uncached() {
        let md_v1 = "## 摘要\n\n这是一段用于测试自动换行与主题切换缓存失效的长段落，包含 **100** 元和 `=SUM(A1:A5)` 以及 [文档](https://example.com)。\n";
        // 与 md_v1 字节长度完全一致、前后缀相同，仅中间数字不同：防止长度/哈希碰撞漏失效
        let md_v2 = "## 摘要\n\n这是一段用于测试自动换行与主题切换缓存失效的长段落，包含 **200** 元和 `=SUM(A1:A5)` 以及 [文档](https://example.com)。\n";
        assert_eq!(md_v1.len(), md_v2.len());

        let ctx_cached = egui::Context::default();
        let ctx_ref = egui::Context::default();
        let mut cache = MarkdownRenderCache::default();

        let run_pair = |width: f32,
                        theme: AppTheme,
                        dark_mode: bool,
                        text: &str,
                        cache: &mut MarkdownRenderCache| {
            let pal = palette_for(theme);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(width + 40.0, 600.0),
                )),
                ..Default::default()
            };
            ctx_cached.style_mut(|s| s.visuals.dark_mode = dark_mode);
            ctx_ref.style_mut(|s| s.visuals.dark_mode = dark_mode);

            let mut ref_h = 0.0_f32;
            let ref_out = ctx_ref.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(width);
                    let y0 = ui.cursor().min.y;
                    render_markdown(ui, text, 13.0, pal.text, "inv_test", pal);
                    ref_h = ui.cursor().min.y - y0;
                });
            });

            reset_test_perf_counters();
            let mut cached_h = 0.0_f32;
            let cached_out = ctx_cached.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(width);
                    let y0 = ui.cursor().min.y;
                    render_markdown_cached(ui, cache, text, 13.0, pal.text, "inv_test", pal);
                    cached_h = ui.cursor().min.y - y0;
                });
            });
            let stats = read_test_perf_counters();
            assert!(
                (cached_h - ref_h).abs() < 0.01,
                "width={width} theme={theme:?}: cached_h={cached_h} != ref_h={ref_h}"
            );
            assert_eq!(
                collect_output_texts(&cached_out),
                collect_output_texts(&ref_out),
                "width={width} theme={theme:?}: cached texts diverged from uncached"
            );
            (stats, cached_h, cached_out)
        };

        // 1) 初始渲染（340px Light）
        let (s1, h_wide, _) = run_pair(340.0, AppTheme::Light, false, md_v1, &mut cache);
        assert_eq!(s1.parse_blocks_calls, 1);
        assert!(s1.layout_job_builds > 0);

        // 2) 同参数复用：0 重建
        let (s2, _, _) = run_pair(340.0, AppTheme::Light, false, md_v1, &mut cache);
        assert_eq!(s2, TestPerfCounters::default());

        // 3) 宽度变窄（180px）：AST 不重解析（parse_blocks == 0），LayoutJob 重建，高度变高且对齐无缓存
        let (s3, h_narrow, _) = run_pair(180.0, AppTheme::Light, false, md_v1, &mut cache);
        assert_eq!(s3.parse_blocks_calls, 0, "width change should reuse parsed AST");
        assert!(s3.layout_job_builds > 0, "width change must rebuild LayoutJobs");
        assert!(h_narrow > h_wide, "narrower width should wrap taller: {h_narrow} vs {h_wide}");

        // 4) 切换深色主题：AST 不重解析，LayoutJob 重建且颜色与无缓存完全一致
        let (s4, _, dark_out) = run_pair(180.0, AppTheme::Dark, true, md_v1, &mut cache);
        assert_eq!(s4.parse_blocks_calls, 0, "theme change should reuse parsed AST");
        assert!(s4.layout_job_builds > 0, "theme change must rebuild LayoutJobs");
        let dark_pal = palette_for(AppTheme::Dark);
        let has_dark_text_color = dark_out.shapes.iter().any(|cs| match &cs.shape {
            egui::epaint::Shape::Text(ts) => ts
                .galley
                .job
                .sections
                .iter()
                .any(|sec| sec.format.color == dark_pal.text),
            _ => false,
        });
        assert!(has_dark_text_color, "dark theme palette color must take effect after invalidation");

        // 5) 等长内容原地修改（"100" -> "200"）：必须失效重解析，输出包含 "200" 而非旧值 "100"
        let (s5, _, mut_out) = run_pair(180.0, AppTheme::Dark, true, md_v2, &mut cache);
        assert_eq!(s5.parse_blocks_calls, 1, "same-length content mutation must invalidate");
        let joined = collect_output_texts(&mut_out).join("\n");
        assert!(joined.contains("200"), "updated text must render: {joined}");
        assert!(!joined.contains("100"), "stale text must not remain: {joined}");
    }

    #[test]
    fn block_level_viewport_culling_skips_offscreen_blocks_and_preserves_scroll_height() {
        let mut md = String::new();
        for i in 0..24 {
            md.push_str(&format!(
                "## 第 {i} 节\n\n第 {i} 段正文内容，附带 **高亮数据 {i}** 与 [链接{i}](https://example.com/{i})。\n\n"
            ));
        }
        md.push_str("尾部流式段落：MARKER_TAIL");

        let ctx_cached = egui::Context::default();
        let ctx_ref = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(380.0, 260.0))),
            ..Default::default()
        };

        let mut ref_total_h = 0.0_f32;
        let _ = ctx_ref.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("cull_ref_scroll")
                    .max_height(220.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(340.0);
                        let y0 = ui.cursor().min.y;
                        render_markdown(ui, &md, 13.0, pal.text, "long_msg", pal);
                        ref_total_h = ui.cursor().min.y - y0;
                    });
            });
        });
        assert!(ref_total_h > 1200.0, "test message must be much taller than viewport: {ref_total_h}");

        let mut cache = MarkdownRenderCache::default();
        let run_scroll_frame = |cache: &mut MarkdownRenderCache, scroll_y: f32, text: &str| {
            let mut total_h = 0.0_f32;
            let out = ctx_cached.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("cull_cached_scroll")
                        .max_height(220.0)
                        .vertical_scroll_offset(scroll_y)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(340.0);
                            let y0 = ui.cursor().min.y;
                            render_markdown_cached(ui, cache, text, 13.0, pal.text, "long_msg", pal);
                            total_h = ui.cursor().min.y - y0;
                        });
                });
            });
            (total_h, out)
        };

        // Frame 1: 首次测量全部 49 个块，高度与无缓存完全一致
        let (h1, _) = run_scroll_frame(&mut cache, 0.0, &md);
        assert!(
            (h1 - ref_total_h).abs() < 0.01,
            "frame 1 measured height {h1} must match uncached {ref_total_h}"
        );
        assert_eq!(cache.last_frame_culled_blocks, 0);
        assert_eq!(cache.last_frame_rendered_blocks, 49);

        // Frame 2: 停留在顶部，视口下方大量块被裁剪，但总滚动高度丝毫不差，且 0 重解析
        reset_test_perf_counters();
        let (h2, out_top) = run_scroll_frame(&mut cache, 0.0, &md);
        assert_eq!(read_test_perf_counters(), TestPerfCounters::default());
        assert!(
            (h2 - ref_total_h).abs() < 0.01,
            "culled total height {h2} drifted from {ref_total_h}"
        );
        assert!(
            cache.last_frame_culled_blocks >= 30,
            "expected >=30 offscreen blocks culled, got {}",
            cache.last_frame_culled_blocks
        );
        let top_texts = collect_output_texts(&out_top).join("\n");
        assert!(top_texts.contains("第 0 节"), "top block must render");
        assert!(!top_texts.contains("MARKER_TAIL"), "offscreen tail block must be culled");

        // Frame 3: 滚到底部并向流式末尾追加 token：上方已冻结块被裁剪且零重解析，底部新 token 正常渲染
        let bottom_scroll = (ref_total_h - 180.0).max(0.0);
        md.push_str("_STREAMED_OK");
        reset_test_perf_counters();
        let (h3, out_bottom) = run_scroll_frame(&mut cache, bottom_scroll, &md);
        let stream_stats = read_test_perf_counters();
        assert_eq!(stream_stats.parse_blocks_calls, 1);
        assert_eq!(stream_stats.parsed_blocks_total, 1);
        assert_eq!(stream_stats.parse_inlines_calls, 1);
        assert!(
            cache.last_frame_culled_blocks >= 30,
            "scrolled-out prefix blocks must remain culled during streaming: {}",
            cache.last_frame_culled_blocks
        );
        let bottom_texts = collect_output_texts(&out_bottom).join("\n");
        assert!(bottom_texts.contains("MARKER_TAIL_STREAMED_OK"), "tail token must render: {bottom_texts}");
        assert!(!bottom_texts.contains("第 0 节"), "top scrolled-out block must be culled");
        assert!(h3 >= ref_total_h - 0.01);
    }

    #[test]
    fn cache_bounds_entries_bytes_idle_frames_and_clears_on_reset() {
        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(360.0, 400.0))),
            ..Default::default()
        };

        // 1) 最大条数 LRU 淘汰
        let mut cache = MarkdownRenderCache::with_limits(4, 1024 * 1024, 100);
        for i in 0..10usize {
            let text = format!("消息 {i} 内容 **加粗**");
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(320.0);
                    render_markdown_cached(ui, &mut cache, &text, 13.0, pal.text, ("m", i), pal);
                });
            });
            assert!(cache.len() <= 4, "cache exceeded max_entries=4: {}", cache.len());
        }
        assert_eq!(cache.len(), 4);
        // 最近 4 条（6..10）应全量命中缓存（0 重解析）
        reset_test_perf_counters();
        for i in 6..10usize {
            let text = format!("消息 {i} 内容 **加粗**");
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(320.0);
                    render_markdown_cached(ui, &mut cache, &text, 13.0, pal.text, ("m", i), pal);
                });
            });
        }
        assert_eq!(read_test_perf_counters(), TestPerfCounters::default());

        // 2) 最大文本字节预算淘汰
        let mut byte_cache = MarkdownRenderCache::with_limits(64, 300, 100);
        for i in 0..6usize {
            let text = format!("msg-{i}: {}", "A".repeat(120));
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(320.0);
                    render_markdown_cached(ui, &mut byte_cache, &text, 13.0, pal.text, ("b", i), pal);
                });
            });
            assert!(
                byte_cache.total_text_bytes() <= 300,
                "byte budget exceeded: {}",
                byte_cache.total_text_bytes()
            );
        }
        assert!(byte_cache.len() <= 2);

        // 3) 空闲帧淘汰（prune_stale）与 clear()
        let mut idle_cache = MarkdownRenderCache::with_limits(16, 1024 * 1024, 3);
        idle_cache.begin_frame();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(320.0);
                render_markdown_cached(ui, &mut idle_cache, "旧消息A", 13.0, pal.text, "old_a", pal);
                render_markdown_cached(ui, &mut idle_cache, "活跃消息B", 13.0, pal.text, "hot_b", pal);
            });
        });
        assert_eq!(idle_cache.len(), 2);

        for _ in 0..4 {
            idle_cache.begin_frame();
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(320.0);
                    render_markdown_cached(ui, &mut idle_cache, "活跃消息B", 13.0, pal.text, "hot_b", pal);
                });
            });
            idle_cache.prune_stale();
        }
        assert_eq!(idle_cache.len(), 1, "stale message A should be pruned after >3 idle frames");
        assert_eq!(idle_cache.total_text_bytes(), "活跃消息B".len());

        idle_cache.clear();
        assert_eq!(idle_cache.len(), 0);
        assert_eq!(idle_cache.total_text_bytes(), 0);
    }

    #[test]
    fn draw_ai_panel_uses_markdown_cache_and_clears_on_clear_conversation() {
        let _env = crate::test_env::TestEnv::new("ai_panel_md_cache_lifecycle");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.messages.push(super::super::AiMessage {
            role: super::super::AiRole::Assistant,
            content: "## 测试面板缓存\n\n| 列A | 列B |\n| --- | --- |\n| 1 | **2** |\n".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };

        // Frame 1: 填充 AiState.markdown_cache
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
        assert_eq!(app.ai.markdown_cache.len(), 1);
        let f1 = read_test_perf_counters();
        assert_eq!(f1.parse_blocks_calls, 1);
        assert_eq!(f1.parse_inlines_calls, 5, "1 heading + 4 table cells = 5 single-pass inline parses");

        // Frame 2: 模拟 busy 流式旋转重绘但内容不变 -> 0 次 markdown 重解析与 LayoutJob 重建
        app.ai.busy = true;
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
        assert_eq!(
            read_test_perf_counters(),
            TestPerfCounters::default(),
            "draw_ai_panel repeat frame must reuse AiState.markdown_cache with 0 rebuilds"
        );

        // 清空对话必须释放缓存
        app.ai.clear_conversation();
        assert_eq!(app.ai.markdown_cache.len(), 0);
        assert_eq!(app.ai.markdown_cache.total_text_bytes(), 0);
    }

    #[test]
    fn galley_cache_reuses_across_frames_and_invalidates_on_font_atlas_and_width() {
        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let md = "\
## 经营分析

- 合计 `=SUM(B2:B10)` 为 **¥1,032.5 万**，参考 [明细](https://example.com)

```excel
=IF(C2=0, 0, (C2-D2)/C2)
```

| 部门 | 营收 | 毛利率 |
| :--- | ---: | ---: |
| 华东区 | 482.0 | **36.2%** |
| 西北区 | 154.0 | 21.8% |
";
        let mut cache = MarkdownRenderCache::default();
        let run_cached = |cache: &mut MarkdownRenderCache, width: f32, selectable: bool| -> f32 {
            let mut h = 0.0_f32;
            let raw_w = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width + 24.0, 640.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw_w, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_max_width(width);
                    ui.set_width(width);
                    let y0 = ui.cursor().min.y;
                    render_markdown_cached_with_selection(
                        ui, cache, md, 13.0, pal.text, "galley_reuse", pal, selectable,
                    );
                    h = ui.cursor().min.y - y0;
                });
            });
            h
        };

        // Frame 1: cold populate builds blocks, layouts, and galleys.
        reset_test_perf_counters();
        let h_320 = run_cached(&mut cache, 320.0, true);
        assert!(read_test_galley_builds() >= 10, "cold render must shape heading, list, code, and table galleys");

        // Frame 2 (same width, selectable=true) & Frame 3 (selectable=false) & Frame 4 (selectable=true):
        // zero re-parse, zero LayoutJob rebuild, zero Galley rebuild.
        for selectable in [true, false, true] {
            reset_test_perf_counters();
            let h = run_cached(&mut cache, 320.0, selectable);
            assert_eq!(read_test_perf_counters(), TestPerfCounters::default());
            assert_eq!(
                read_test_galley_builds(),
                0,
                "repeat frame (selectable={selectable}) must reuse cached Arc<Galley> with 0 builds"
            );
            assert!((h - h_320).abs() < 0.01);
        }

        // Font atlas swap: must rebuild galleys cleanly WITHOUT re-parsing blocks/inlines or rebuilding LayoutJobs.
        let mut defs = ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone());
        let prop = defs.families[&egui::FontFamily::Proportional].clone();
        defs.families
            .insert(egui::FontFamily::Name("md-galley-atlas-swap".into()), prop);
        ctx.set_fonts(defs);
        reset_test_perf_counters();
        let _ = run_cached(&mut cache, 320.0, true);
        let after_swap = read_test_perf_counters();
        assert_eq!(after_swap.parse_blocks_calls, 0, "atlas swap must not re-parse AST");
        assert_eq!(after_swap.parse_inlines_calls, 0, "atlas swap must not re-parse inlines");
        assert_eq!(after_swap.layout_job_builds, 0, "atlas swap must reuse existing LayoutJobs");
        assert!(
            read_test_galley_builds() >= 10,
            "atlas swap must invalidate cached galleys and rebuild against new atlas"
        );
        reset_test_perf_counters();
        let _ = run_cached(&mut cache, 320.0, true);
        assert_eq!(read_test_galley_builds(), 0, "post-swap steady frame must hit galley cache again");

        // Width change (320 -> 220): rebuilds galleys and matches uncached height.
        reset_test_perf_counters();
        let h_220 = run_cached(&mut cache, 220.0, true);
        assert!(read_test_galley_builds() > 0, "width change must re-shape galleys");
        let mut ref_h_220 = 0.0_f32;
        let raw_220 = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(244.0, 640.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw_220, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_max_width(220.0);
                ui.set_width(220.0);
                let y0 = ui.cursor().min.y;
                render_markdown(ui, md, 13.0, pal.text, "galley_ref_220", pal);
                ref_h_220 = ui.cursor().min.y - y0;
            });
        });
        assert!(
            (h_220 - ref_h_220).abs() < 0.5,
            "resized cached height {h_220} must match uncached {ref_h_220}"
        );
    }

    #[test]
    fn perf_streaming_code_chunks_and_table_col_ws_stabilize() {
        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(420.0, 640.0))),
            ..Default::default()
        };
        let mut cache = MarkdownRenderCache::default();

        // 1) Streaming a 110-line code block splits into 3 chunks (48 + 48 + tail) and
        //    reuses the first 2 chunks' LayoutJobs + Galleys when line 111 arrives.
        let mut code_md = String::from("```python\n");
        for i in 0..110 {
            code_md.push_str(&format!("x_{i} = {i}\n"));
        }
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(360.0);
                render_markdown_cached(ui, &mut cache, &code_md, 13.0, pal.text, "stream_code", pal);
            });
        });
        code_md.push_str("x_110 = 110\n");
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(360.0);
                render_markdown_cached(ui, &mut cache, &code_md, 13.0, pal.text, "stream_code", pal);
            });
        });
        let counters = read_test_perf_counters();
        assert_eq!(
            counters.layout_job_builds, 1,
            "streaming append to tail code chunk must only rebuild 1 chunk LayoutJob, got {counters:?}"
        );
        assert_eq!(
            read_test_galley_builds(),
            1,
            "streaming append to tail code chunk must only shape 1 tail galley"
        );

        // 2) Streaming table append with small display-width variation stabilizes col_ws
        //    and avoids re-shaping all previous rows' galleys.
        let mut table_md = String::from("| ColA | ColB |\n| --- | --- |\n");
        for i in 0..20 {
            table_md.push_str(&format!("| item_{i} | 100.{i} |\n"));
        }
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(360.0);
                render_markdown_cached(ui, &mut cache, &table_md, 13.0, pal.text, "stream_tbl", pal);
            });
        });
        table_md.push_str("| item_20_x | 100.20 |\n");
        reset_test_perf_counters();
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(360.0);
                render_markdown_cached(ui, &mut cache, &table_md, 13.0, pal.text, "stream_tbl", pal);
            });
        });
        assert!(
            read_test_galley_builds() <= 4,
            "stabilized streaming table must not rebuild all 20 prior rows' galleys, got {}",
            read_test_galley_builds()
        );
    }

    /// F46: char-by-char streaming across an unclosed code block (with CRLF,
    /// empty lines, chunk boundary >48 lines, and closing fence) and a table
    /// (with incomplete rows, column-width spike, mid-stream break, and resize)
    /// must match a full `parse_blocks` at every prefix.
    #[test]
    fn f46_incremental_open_code_and_table_match_full_parse_char_by_char() {
        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(420.0, 640.0))),
            ..Default::default()
        };
        let mut full = String::from("```python\r\n");
        for i in 0..54 {
            if i == 10 {
                full.push_str("\r\n");
            } else {
                full.push_str(&format!("v_{i} = {i}\n"));
            }
        }
        full.push_str("```\n\n| Name | Value |\n| :--- | ---: |\n");
        for i in 0..8 {
            if i == 4 {
                full.push_str("| super_long_column_label_exceeding_hysteresis_width | 999999 |\n");
            } else {
                full.push_str(&format!("| r{i} | {i} |\n"));
            }
        }
        full.push_str("\n## Summary\nDone.\n");

        let mut cache = MarkdownRenderCache::default();
        let mut prefix = String::new();
        let mut step = 0usize;
        for ch in full.chars() {
            prefix.push(ch);
            step += 1;
            let width = if step % 97 == 0 { 280.0 } else { 360.0 };
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(width);
                    render_markdown_cached(ui, &mut cache, &prefix, 13.0, pal.text, "f46_eq", pal);
                });
            });
            let expected = parse_blocks(&prefix);
            let entry = cache.entries.values().next().expect("cached entry");
            let actual: Vec<MdBlock> = entry
                .finalized
                .iter()
                .chain(entry.tail.iter())
                .map(|cb| cb.block.clone())
                .collect();
            assert_eq!(
                actual, expected,
                "incremental parse diverged from full parse at step {step} (len {})",
                prefix.len()
            );
            // Also check prepared code chunk slices match `split_code_chunks_with_starts`.
            for cb in entry.finalized.iter().chain(entry.tail.iter()) {
                if let (MdBlock::CodeBlock { code, .. }, Some(PreparedBlock::CodeBlock(prep))) =
                    (&cb.block, &cb.prepared)
                {
                    let expected_chunks: Vec<&str> = split_code_chunks_with_starts(code)
                        .into_iter()
                        .map(|(_, s)| s)
                        .collect();
                    let actual_chunks: Vec<&str> =
                        prep.chunks.iter().map(|c| c.text.as_str()).collect();
                    assert_eq!(actual_chunks, expected_chunks);
                }
            }
        }
    }

    /// F46: streaming appends inside long unclosed code blocks and open tables
    /// do O(delta) work with zero full-tail `parse_blocks_spanned` calls.
    #[test]
    fn f46_streaming_unclosed_code_and_table_avoid_reparse_quadratic_work() {
        let ctx = egui::Context::default();
        let pal = palette_for(AppTheme::Light);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(420.0, 640.0))),
            ..Default::default()
        };
        let mut cache = MarkdownRenderCache::default();

        // 1) 120-line unclosed code block streamed one line per frame after initial seed.
        let mut code_md = String::from("```rust\nlet seed = 0;\n");
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(360.0);
                render_markdown_cached(ui, &mut cache, &code_md, 13.0, pal.text, "f46_code", pal);
            });
        });
        reset_test_perf_counters();
        for i in 1..=120 {
            code_md.push_str(&format!("let line_{i} = {i};\n"));
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(360.0);
                    render_markdown_cached(ui, &mut cache, &code_md, 13.0, pal.text, "f46_code", pal);
                });
            });
        }
        let code_counters = read_test_perf_counters();
        assert_eq!(
            code_counters.parse_blocks_calls, 0,
            "streaming unclosed code lines must not re-run parse_blocks_spanned: {code_counters:?}"
        );
        // 120 appended lines across ~3 chunk boundaries => at most ~125 chunk LayoutJob builds (O(N), not O(N^2)).
        assert!(
            code_counters.layout_job_builds <= 130,
            "expected O(N) chunk LayoutJob builds, got {code_counters:?}"
        );

        // 2) 100-row open table streamed one row per frame after header + seed row.
        let mut tbl_md = String::from("| ColA | ColB |\n| --- | --- |\n| r0 | 0 |\n");
        let _ = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(360.0);
                render_markdown_cached(ui, &mut cache, &tbl_md, 13.0, pal.text, "f46_tbl", pal);
            });
        });
        reset_test_perf_counters();
        for i in 1..=100 {
            tbl_md.push_str(&format!("| r{i} | {i} |\n"));
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(360.0);
                    render_markdown_cached(ui, &mut cache, &tbl_md, 13.0, pal.text, "f46_tbl", pal);
                });
            });
        }
        let tbl_counters = read_test_perf_counters();
        assert_eq!(
            tbl_counters.parse_blocks_calls, 0,
            "streaming open table rows must not re-run parse_blocks_spanned: {tbl_counters:?}"
        );
        // Exactly 2 cells per new row => 200 inline parses total (O(R), not O(R^2)).
        assert_eq!(
            tbl_counters.parse_inlines_calls, 200,
            "each appended table row must parse only its own 2 cells: {tbl_counters:?}"
        );
    }
}

#[cfg(test)]
mod m5p2a_r;
