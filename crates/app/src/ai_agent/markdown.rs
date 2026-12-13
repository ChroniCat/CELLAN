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

/// 将任意（含流式未闭合）Markdown 文本解析为块级 AST；永不 panic。
pub(crate) fn parse_blocks(input: &str) -> Vec<MdBlock> {
    let lines: Vec<&str> = input.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // 1. 围栏代码块（``` 或 ~~~）
        if let Some((fence_ch, fence_len, lang)) = parse_fence_open(trimmed) {
            i += 1;
            let mut code_lines = Vec::new();
            let mut closed = false;
            while i < lines.len() {
                if is_fence_close(lines[i].trim(), fence_ch, fence_len) {
                    closed = true;
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(MdBlock::CodeBlock {
                lang: lang.to_owned(),
                code: code_lines.join("\n"),
                closed,
            });
            continue;
        }

        // 2. 水平分隔线（--- / *** / ___）
        if is_horizontal_rule(trimmed) {
            blocks.push(MdBlock::Rule);
            i += 1;
            continue;
        }

        // 3. ATX 标题（# / ## / ###；必须后跟空格，避免误伤 #REF! / #N/A）
        if let Some((level, text)) = parse_heading(trimmed) {
            blocks.push(MdBlock::Heading {
                level,
                text: text.to_owned(),
            });
            i += 1;
            continue;
        }

        // 4. Markdown 表格（当前行含 `|` 且下一行为合法分隔行）
        if i + 1 < lines.len()
            && raw.contains('|')
            && let Some(alignments) = parse_table_separator(lines[i + 1])
        {
            let mut headers = split_table_row(raw);
            let col_count = headers.len().max(alignments.len()).max(1);
            headers.resize(col_count, String::new());
            let mut aligns = alignments;
            aligns.resize(col_count, TableAlign::Left);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_trim = lines[i].trim();
                if row_trim.is_empty()
                    || !lines[i].contains('|')
                    || parse_fence_open(row_trim).is_some()
                    || parse_heading(row_trim).is_some()
                {
                    break;
                }
                let mut cells = split_table_row(lines[i]);
                cells.resize(col_count, String::new());
                cells.truncate(col_count);
                rows.push(cells);
                i += 1;
            }
            blocks.push(MdBlock::Table {
                headers,
                alignments: aligns,
                rows,
            });
            continue;
        }

        // 5. 引用块（> ...）
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let qt = lines[i].trim();
                if let Some(rest) = qt.strip_prefix('>') {
                    quote_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::Blockquote(quote_lines));
            continue;
        }

        // 6. 无序列表（- / * / + / •）
        if parse_bullet_item(raw).is_some() {
            let mut items: Vec<String> = Vec::new();
            while i < lines.len() {
                if let Some(item_text) = parse_bullet_item(lines[i]) {
                    items.push(item_text.to_owned());
                    i += 1;
                } else if (lines[i].starts_with("  ") || lines[i].starts_with('\t'))
                    && !lines[i].trim().is_empty()
                    && !items.is_empty()
                    && parse_ordered_item(lines[i]).is_none()
                    && parse_fence_open(lines[i].trim()).is_none()
                {
                    if let Some(last) = items.last_mut() {
                        last.push('\n');
                        last.push_str(lines[i].trim());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::BulletList(items));
            continue;
        }

        // 7. 有序列表（1. / 2.）
        if parse_ordered_item(raw).is_some() {
            let mut items: Vec<(String, String)> = Vec::new();
            while i < lines.len() {
                if let Some((num, item_text)) = parse_ordered_item(lines[i]) {
                    items.push((num, item_text.to_owned()));
                    i += 1;
                } else if (lines[i].starts_with("  ") || lines[i].starts_with('\t'))
                    && !lines[i].trim().is_empty()
                    && !items.is_empty()
                    && parse_bullet_item(lines[i]).is_none()
                    && parse_fence_open(lines[i].trim()).is_none()
                {
                    if let Some((_, last)) = items.last_mut() {
                        last.push('\n');
                        last.push_str(lines[i].trim());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::OrderedList(items));
            continue;
        }

        // 8. 普通段落（保留单换行，贴合中文大模型分段习惯）
        let mut para_lines = vec![raw.trim_end()];
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let nt = next.trim();
            if nt.is_empty()
                || parse_fence_open(nt).is_some()
                || is_horizontal_rule(nt)
                || parse_heading(nt).is_some()
                || nt.starts_with('>')
                || parse_bullet_item(next).is_some()
                || parse_ordered_item(next).is_some()
                || (i + 1 < lines.len()
                    && next.contains('|')
                    && parse_table_separator(lines[i + 1]).is_some())
            {
                break;
            }
            para_lines.push(next.trim_end());
            i += 1;
        }
        blocks.push(MdBlock::Paragraph(para_lines.join("\n")));
    }

    blocks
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

fn render_inline_text_aligned(
    ui: &mut egui::Ui,
    text: &str,
    size: f32,
    color: Color32,
    pal: ThemePalette,
    max_w: f32,
    base_bold: bool,
    halign: egui::Align,
) {
    let (mut job, links) =
        build_inline_job_with_links(ui.ctx(), text, size, color, pal, max_w, base_bold);
    job.halign = halign;
    if links.is_empty() {
        ui.add(egui::Label::new(job).selectable(true).wrap());
        return;
    }
    let galley = ui.fonts(|f| f.layout_job(job));
    let resp = ui.add(egui::Label::new(galley.clone()).selectable(true));
    let galley_pos = match galley.job.halign {
        egui::Align::LEFT => resp.rect.left_top(),
        egui::Align::Center => resp.rect.center_top(),
        egui::Align::RIGHT => resp.rect.right_top(),
    };
    if let Some(hover_pos) = resp.hover_pos() {
        if let Some(url) = hit_test_link(&galley, hover_pos - galley_pos, &links) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            egui::show_tooltip_text(
                ui.ctx(),
                ui.layer_id(),
                resp.id.with("md_link_tip"),
                url,
            );
        }
    }
    if resp.clicked() {
        if let Some(click_pos) = resp.interact_pointer_pos() {
            if let Some(url) = hit_test_link(&galley, click_pos - galley_pos, &links) {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
            }
        }
    }
}

fn render_inline_paragraph(
    ui: &mut egui::Ui,
    text: &str,
    size: f32,
    color: Color32,
    pal: ThemePalette,
) {
    let max_w = ui.available_width().max(40.0);
    render_inline_text_aligned(ui, text, size, color, pal, max_w, false, egui::Align::LEFT);
}

/// 在开放式 AI 对话画布上渲染完整 Markdown 内容（支持流式增量更新，零宽度漂移）。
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

        for (bi, block) in blocks.iter().enumerate() {
            match block {
                MdBlock::Heading { level, text } => {
                    if bi > 0 {
                        ui.add_space(if *level == 1 { 6.0 } else { 4.0 });
                    }
                    let (h_size, font, code_size) = match level {
                        1 => (16.0, ui_kit::ui_bold_in(ui.ctx(), 16.0), 14.0),
                        2 => (14.0, ui_kit::medium_in(ui.ctx(), 14.0), 13.0),
                        _ => (13.0, ui_kit::medium_in(ui.ctx(), 13.0), 12.0),
                    };
                    let mut job = LayoutJob::default();
                    job.wrap.max_width = ui.available_width().max(40.0);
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
                    let mut links = Vec::new();
                    let mut char_cursor = 0usize;
                    let mut prev_was_code = false;
                    let mut prev_ended_ws = true;
                    // 标题内同样兼容 ** / ` 剥离与代码徽章（零 \u{2009} 字符污染）
                    for span in parse_inlines(text) {
                        match span {
                            InlineSpan::Code(code) => {
                                let (code_bg, code_fg) =
                                    if pal.theme == crate::theme::AppTheme::HighContrast {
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
                                let lead = if char_cursor > 0 && !prev_ended_ws {
                                    2.0
                                } else {
                                    0.0
                                };
                                job.append(&code, lead, code_fmt);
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
                                prev_ended_ws =
                                    label.chars().next_back().is_none_or(char::is_whitespace);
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
                                prev_ended_ws =
                                    t.chars().next_back().is_none_or(char::is_whitespace);
                            }
                        }
                    }
                    if links.is_empty() {
                        ui.add(egui::Label::new(job).selectable(true).wrap());
                    } else {
                        let galley = ui.fonts(|f| f.layout_job(job));
                        let resp = ui.add(egui::Label::new(galley.clone()).selectable(true));
                        let galley_pos = resp.rect.left_top();
                        if let Some(hover_pos) = resp.hover_pos() {
                            if let Some(url) = hit_test_link(&galley, hover_pos - galley_pos, &links)
                            {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                egui::show_tooltip_text(
                                    ui.ctx(),
                                    ui.layer_id(),
                                    resp.id.with("md_hlink_tip"),
                                    url,
                                );
                            }
                        }
                        if resp.clicked() {
                            if let Some(click_pos) = resp.interact_pointer_pos() {
                                if let Some(url) =
                                    hit_test_link(&galley, click_pos - galley_pos, &links)
                                {
                                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                                }
                            }
                        }
                    }
                }

                MdBlock::Paragraph(p) => {
                    render_inline_paragraph(ui, p, base_size, color, pal);
                }

                MdBlock::BulletList(items) => {
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        for item in items {
                            let row_w = ui.available_width().max(60.0);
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
                                    render_inline_paragraph(ui, item, base_size, color, pal);
                                });
                            });
                        }
                    });
                }

                MdBlock::OrderedList(items) => {
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let marker_font = ui_kit::medium_in(ui.ctx(), 12.0);
                        let max_mw = items
                            .iter()
                            .map(|(m, _)| {
                                ui.painter()
                                    .layout_no_wrap(
                                        m.clone(),
                                        marker_font.clone(),
                                        Color32::PLACEHOLDER,
                                    )
                                    .size()
                                    .x
                            })
                            .fold(14.0_f32, f32::max);
                        let marker_w = (max_mw + 6.0).ceil().max(22.0);
                        for (marker, item) in items {
                            let row_w = ui.available_width().max(60.0);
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
                                    marker_font.clone(),
                                    pal.text_weak,
                                );
                                ui.vertical(|ui| {
                                    ui.set_max_width((row_w - marker_w).max(40.0));
                                    render_inline_paragraph(ui, item, base_size, color, pal);
                                });
                            });
                        }
                    });
                }

                MdBlock::CodeBlock { lang, code, .. } => {
                    render_code_block(ui, root_id.with(("code", bi)), lang, code, pal, avail_w);
                }

                MdBlock::Table {
                    headers,
                    alignments,
                    rows,
                } => {
                    render_table(
                        ui,
                        root_id.with(("table", bi)),
                        headers,
                        alignments,
                        rows,
                        pal,
                        avail_w,
                    );
                }

                MdBlock::Blockquote(lines) => {
                    let quote_text = lines.join("\n");
                    let q_w = ui.available_width().max(60.0);
                    let resp = ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.set_max_width((q_w - 12.0).max(40.0));
                            render_inline_paragraph(ui, &quote_text, 12.0, pal.text_weak, pal);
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

                MdBlock::Rule => {
                    let (r, _) = ui.allocate_exact_size(Vec2::new(avail_w, 8.0), Sense::hover());
                    let y = r.center().y;
                    ui.painter().line_segment(
                        [egui::pos2(r.left(), y), egui::pos2(r.right(), y)],
                        Stroke::new(1.0_f32, pal.chrome_separator()),
                    );
                }
            }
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

fn render_code_block(
    ui: &mut egui::Ui,
    block_id: egui::Id,
    lang: &str,
    code: &str,
    pal: ThemePalette,
    avail_w: f32,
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
            let max_lang_w = (hdr_w - copy_w - 22.0).max(24.0);
            let mut lang_job = LayoutJob::simple_singleline(
                lang_lbl.to_owned(),
                ui_kit::medium_in(ui.ctx(), 11.0),
                cp.lang_fg,
            );
            lang_job.wrap = egui::text::TextWrapping::truncate_at_width(max_lang_w);
            let lang_galley = ui.painter().layout_job(lang_job);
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
                            let mut job = LayoutJob::default();
                            job.wrap.max_width = f32::INFINITY;
                            job.append(
                                code,
                                0.0,
                                TextFormat {
                                    font_id: FontId::new(12.0, FontFamily::Monospace),
                                    color: pal.text,
                                    line_height: Some(18.0),
                                    ..Default::default()
                                },
                            );
                            ui.add(egui::Label::new(job).selectable(true));
                        });
                });
        });
}

fn render_table(
    ui: &mut egui::Ui,
    table_id: egui::Id,
    headers: &[String],
    alignments: &[TableAlign],
    rows: &[Vec<String>],
    pal: ThemePalette,
    avail_w: f32,
) {
    let ncols = headers.len().max(1);
    let inner_w = (avail_w - 2.0).max(80.0);

    let copied_id = table_id.with("tsv_copied_until");
    let now = ui.ctx().input(|i| i.time);
    let copied_until = ui.ctx().data(|d| d.get_temp::<f64>(copied_id).unwrap_or(0.0));
    let show_copied = copied_until > now;
    if show_copied && !crate::debug_flags::shot() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(180));
    }

    // 按去标记后的内容显示宽度分配列宽，保底最小列宽 68px；宽表自动进入横向滚动而非挤扁至 2 字
    let mut weights = vec![4usize; ncols];
    let display_len = |s: &str| -> usize {
        strip_inline_markdown(s)
            .chars()
            .map(|c| if c.is_ascii() { 1 } else { 2 })
            .sum::<usize>()
            .clamp(4, 24)
    };
    for (c, h) in headers.iter().enumerate() {
        weights[c] = weights[c].max(display_len(h));
    }
    for row in rows {
        for (c, cell) in row.iter().take(ncols).enumerate() {
            weights[c] = weights[c].max(display_len(cell));
        }
    }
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
    let table_w: f32 = col_ws.iter().sum::<f32>().min(if min_total <= inner_w {
        inner_w
    } else {
        f32::INFINITY
    });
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
            let table_meta = if crate::i18n::is_en() {
                format!("Table · {} rows × {} cols", rows.len(), ncols)
            } else {
                format!("表格 · {} 行 × {} 列", rows.len(), ncols)
            };
            let meta_max_w = (copy_rect.left() - bar_r.left() - 14.0).max(24.0);
            let mut meta_job = LayoutJob::simple_singleline(
                table_meta,
                FontId::proportional(11.0),
                pal.text_weak,
            );
            meta_job.wrap = egui::text::TextWrapping::truncate_at_width(meta_max_w);
            let meta_g = ui.painter().layout_job(meta_job);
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
                ui.ctx().copy_text(table_to_tsv(headers, rows));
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
                            paint_table_row(ui, headers, alignments, &col_ws, true, pal);
                        });

                    // 数据行（首行采用表头加强分割线，隔行柔和斑马底纹提升可读性）
                    for (ri, row) in rows.iter().enumerate() {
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
                            paint_table_row(ui, row, alignments, &col_ws, false, pal);
                        });
                    }
                });
        });
}

fn paint_table_row(
    ui: &mut egui::Ui,
    cells: &[String],
    alignments: &[TableAlign],
    col_ws: &[f32],
    is_header: bool,
    pal: ThemePalette,
) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (ci, &cw) in col_ws.iter().enumerate() {
            let cell_txt = cells.get(ci).map(String::as_str).unwrap_or("");
            let align = alignments.get(ci).copied().unwrap_or(TableAlign::Left);
            let layout_align = match align {
                TableAlign::Left => egui::Align::Min,
                TableAlign::Center => egui::Align::Center,
                TableAlign::Right => egui::Align::Max,
            };
            ui.allocate_ui_with_layout(
                Vec2::new(cw, 0.0),
                egui::Layout::top_down(layout_align),
                |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(8, 0))
                        .show(ui, |ui| {
                            let content_w = (cw - 16.0).max(20.0);
                            render_inline_text_aligned(
                                ui,
                                cell_txt,
                                12.0,
                                pal.text,
                                pal,
                                content_w,
                                is_header,
                                layout_align,
                            );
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
}
