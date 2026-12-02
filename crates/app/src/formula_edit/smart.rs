//! Smart formula editing: auto-pairing `( )` / `" "`, type-over, Backspace pair-delete,
//! parenthesis matching analysis, commit-time auto-closing, cursor sync and argument spans.

use super::{byte_index_of_char, formula_open_paren_at};
use crate::EditState;
use eframe::egui;

/// Lexical context at a byte position in a formula (ignoring escaped quotes / structured refs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LexState {
    pub in_str: bool,
    pub in_quote: bool,
    pub bracket: usize,
}

impl LexState {
    #[inline]
    pub fn in_non_code(self) -> bool {
        self.in_str || self.in_quote || self.bracket > 0
    }
}

/// Scans `buf[..byte_pos]` and returns whether the position lies inside `"..."` strings,
/// `'...'` single-quoted sheet names, or `[...]` structured/external references.
pub(super) fn lex_state_at(buf: &str, byte_pos: usize) -> LexState {
    let limit = byte_pos.min(buf.len());
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut st = LexState::default();
    while i < limit {
        let b = bytes[i];
        if st.in_str {
            if b == b'"' {
                if i + 1 < limit && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                st.in_str = false;
            }
            i += 1;
            continue;
        }
        if st.in_quote {
            if b == b'\'' {
                if i + 1 < limit && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                st.in_quote = false;
            }
            i += 1;
            continue;
        }
        if st.bracket > 0 {
            if b == b'\''
                && i + 1 < limit
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                st.bracket += 1;
            } else if b == b']' {
                st.bracket -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => st.in_str = true,
            b'\'' => st.in_quote = true,
            b'[' => st.bracket += 1,
            _ => {}
        }
        i += 1;
    }
    st
}

/// Net `(` minus `)` balance in `buf`, skipping `"..."`, `'...'` and `[...]`.
pub(super) fn paren_balance(buf: &str) -> i32 {
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quote = false;
    let mut bracket = 0usize;
    let mut open = 0i32;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\''
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                bracket += 1;
            } else if b == b']' {
                bracket -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket += 1,
            b'(' => open += 1,
            b')' => open -= 1,
            _ => {}
        }
        i += 1;
    }
    open
}

/// Whether double quotes in `buf` are balanced outside `'...'` sheet names and `[...]` refs.
pub(super) fn quotes_balanced(buf: &str) -> bool {
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quote = false;
    let mut bracket = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\''
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                bracket += 1;
            } else if b == b']' {
                bracket -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket += 1,
            _ => {}
        }
        i += 1;
    }
    !in_str
}

/// Whether auto-inserting a closing delimiter (`)` or `"`) is appropriate right before `next_ch`.
/// Returns `true` at EOF, before whitespace, delimiters, or binary operators; returns `false`
/// before operands (`A1`, `$A$1`, `"x"`, `'Sheet'!A1`, `(x)`, `{1}`, `[col]`) so wrapping works cleanly.
#[inline]
pub(super) fn should_auto_close_after(next_ch: Option<char>) -> bool {
    match next_ch {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    ')' | ',' | ';' | '}' | ']' | '+' | '-' | '*' | '/' | '^' | '&' | '=' | '<' | '>'
                )
        }
    }
}

/// Result of smart formula typing interception before `TextEdit::show`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SmartEditOutcome {
    /// True if buffer or caret was modified (caller should clear pick_span / sync state).
    pub handled: bool,
    /// True if `ed.buf` itself changed (false for pure type-over caret movement).
    pub buf_changed: bool,
}

/// Matched and unmatched parenthesis byte spans around the caret (for formula syntax highlighting).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ParenAnalysis {
    /// `(open_byte, close_byte)` of the matched pair adjacent to the caret, if any.
    pub active_pair: Option<(usize, usize)>,
    /// Sorted byte offsets of all unmatched `(` or `)` outside strings/quotes/brackets.
    pub unmatched: Vec<usize>,
    /// All matched pairs `(open_byte, close_byte, nesting_depth)`.
    pub pairs: Vec<(usize, usize, usize)>,
}

/// Analyzes matching and unmatched parentheses in a formula relative to `caret_chars`.
pub(crate) fn analyze_formula_parens(buf: &str, caret_chars: usize) -> ParenAnalysis {
    let mut out = ParenAnalysis::default();
    if !buf.starts_with('=') {
        return out;
    }
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quote = false;
    let mut bracket = 0usize;
    let mut stack: Vec<(usize, usize)> = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\''
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                bracket += 1;
            } else if b == b']' {
                bracket -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket += 1,
            b'(' => stack.push((i, stack.len())),
            b')' => {
                if let Some((open, depth)) = stack.pop() {
                    out.pairs.push((open, i, depth));
                } else {
                    out.unmatched.push(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    for (open, _) in stack {
        out.unmatched.push(open);
    }
    out.unmatched.sort_unstable();

    if caret_chars <= buf.chars().count() {
        let caret_b = byte_index_of_char(buf, caret_chars);
        let find_pair = |pos: usize| -> Option<(usize, usize)> {
            out.pairs
                .iter()
                .find(|&&(op, cl, _)| op == pos || cl == pos)
                .map(|&(op, cl, _)| (op, cl))
        };
        out.active_pair = caret_b
            .checked_sub(1)
            .and_then(find_pair)
            .or_else(|| (caret_b < buf.len()).then(|| find_pair(caret_b)).flatten());
    }
    out
}

/// Pure smart character handler for formulas (`(`, `)`, `"`).
///
/// - `(`: wraps non-empty selection in `(sel)`, or auto-pairs `(|)` when outside strings/quotes/brackets
///   and the following character allows auto-closing.
/// - `)`: skips over an immediately following `)` when parens are already balanced (`paren_balance <= 0`).
/// - `"`: wraps non-empty selection in `"sel"`, auto-pairs `"|"` outside strings, or skips over a
///   closing `"` inside a balanced string literal.
///
/// Returns `Some((new_buf, new_caret_chars))` if intercepted, or `None` to fall back to default typing.
pub(crate) fn smart_handle_formula_char(
    buf: &str,
    sel: (usize, usize),
    ch: char,
) -> Option<(String, usize)> {
    if !buf.starts_with('=') {
        return None;
    }
    let len = buf.chars().count();
    let s = sel.0.min(sel.1).min(len);
    let e = sel.0.max(sel.1).min(len);
    let bs = byte_index_of_char(buf, s);
    let be = byte_index_of_char(buf, e);
    let st = lex_state_at(buf, bs);

    match ch {
        '(' => {
            if st.in_non_code() {
                return None;
            }
            if s < e {
                let mut out = String::with_capacity(buf.len() + 2);
                out.push_str(&buf[..bs]);
                out.push('(');
                out.push_str(&buf[bs..be]);
                out.push(')');
                out.push_str(&buf[be..]);
                Some((out, e + 2))
            } else {
                let next_ch = buf[bs..].chars().next();
                if should_auto_close_after(next_ch) {
                    let mut out = String::with_capacity(buf.len() + 2);
                    out.push_str(&buf[..bs]);
                    out.push_str("()");
                    out.push_str(&buf[bs..]);
                    Some((out, s + 1))
                } else {
                    None
                }
            }
        }
        ')' => {
            if s != e || st.in_non_code() {
                return None;
            }
            if buf[bs..].starts_with(')') && paren_balance(buf) <= 0 {
                Some((buf.to_string(), s + 1))
            } else {
                None
            }
        }
        '"' => {
            if st.in_quote || st.bracket > 0 {
                return None;
            }
            if s < e {
                if st.in_str {
                    return None;
                }
                let mut out = String::with_capacity(buf.len() + 2);
                out.push_str(&buf[..bs]);
                out.push('"');
                out.push_str(&buf[bs..be]);
                out.push('"');
                out.push_str(&buf[be..]);
                Some((out, e + 2))
            } else if st.in_str {
                if buf[bs..].starts_with('"') && quotes_balanced(buf) {
                    Some((buf.to_string(), s + 1))
                } else {
                    None
                }
            } else {
                let next_ch = buf[bs..].chars().next();
                if should_auto_close_after(next_ch) {
                    let mut out = String::with_capacity(buf.len() + 2);
                    out.push_str(&buf[..bs]);
                    out.push_str("\"\"");
                    out.push_str(&buf[bs..]);
                    Some((out, s + 1))
                } else {
                    None
                }
            }
        }
        _ => None,
    }
}

/// Pure smart Backspace pair-delete for empty pairs `(|)` and `"|"`.
/// Returns `Some((new_buf, new_caret_chars))` if an empty pair was deleted, else `None`.
pub(crate) fn smart_handle_formula_backspace(buf: &str, caret: usize) -> Option<(String, usize)> {
    if !buf.starts_with('=') || caret == 0 {
        return None;
    }
    let len = buf.chars().count();
    if caret >= len {
        return None;
    }
    let b_caret = byte_index_of_char(buf, caret);
    let prev_ch = buf[..b_caret].chars().next_back()?;
    let next_ch = buf[b_caret..].chars().next()?;
    let b_prev = b_caret - prev_ch.len_utf8();
    let b_next_end = b_caret + next_ch.len_utf8();
    match (prev_ch, next_ch) {
        ('(', ')') => {
            let st_before = lex_state_at(buf, b_prev);
            if st_before.in_non_code() || paren_balance(buf) > 0 {
                return None;
            }
            let mut out = String::with_capacity(buf.len() - 2);
            out.push_str(&buf[..b_prev]);
            out.push_str(&buf[b_next_end..]);
            Some((out, caret - 1))
        }
        ('"', '"') => {
            let st_before = lex_state_at(buf, b_prev);
            if st_before.in_non_code() || !quotes_balanced(buf) {
                return None;
            }
            let mut out = String::with_capacity(buf.len() - 2);
            out.push_str(&buf[..b_prev]);
            out.push_str(&buf[b_next_end..]);
            Some((out, caret - 1))
        }
        _ => None,
    }
}

/// Auto-closes unbalanced `(` at the end of a `=` formula on commit,
/// skipping `"..."` strings (with `""` escapes), `'...'` sheet names (with `''` escapes),
/// and `[...]` structured/external references. Does not modify non-formulas or unclosed strings.
pub(crate) fn auto_close_formula_parens(buf: &str) -> String {
    if !buf.trim_start().starts_with('=') {
        return buf.to_string();
    }
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quote = false;
    let mut bracket = 0usize;
    let mut open = 0i32;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\''
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                bracket += 1;
            } else if b == b']' {
                bracket -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket += 1,
            b'(' => open += 1,
            b')' => open -= 1,
            _ => {}
        }
        i += 1;
    }
    if open > 0 && !in_str && !in_quote && bracket == 0 {
        let mut out = String::with_capacity(buf.len() + open as usize);
        out.push_str(buf);
        for _ in 0..open {
            out.push(')');
        }
        out
    } else {
        buf.to_string()
    }
}

/// Immediately synchronizes `egui::TextEdit`'s stored cursor/selection range in egui memory.
/// Passing `(pos, pos)` sets a collapsed caret; passing `(start, end)` selects `start..end`.
pub(crate) fn sync_text_edit_cursor(
    ctx: &egui::Context,
    edit_id: egui::Id,
    char_range: (usize, usize),
) {
    let mut st = egui::TextEdit::load_state(ctx, edit_id).unwrap_or_default();
    let range = if char_range.0 == char_range.1 {
        egui::text::CCursorRange::one(egui::text::CCursor::new(char_range.0))
    } else {
        egui::text::CCursorRange::two(
            egui::text::CCursor::new(char_range.0),
            egui::text::CCursor::new(char_range.1),
        )
    };
    st.cursor.set_char_range(Some(range));
    st.store(ctx, edit_id);
}

#[inline]
fn is_plain_backspace(ev: &egui::Event) -> bool {
    matches!(
        ev,
        egui::Event::Key {
            key: egui::Key::Backspace,
            pressed: true,
            modifiers,
            ..
        } if !modifiers.command && !modifiers.ctrl && !modifiers.alt && !modifiers.shift
    )
}

#[inline]
fn smart_trigger_char(ev: &egui::Event) -> Option<char> {
    if let egui::Event::Text(t) = ev {
        let mut chars = t.chars();
        if let (Some(ch), None) = (chars.next(), chars.next())
            && matches!(ch, '(' | ')' | '"')
        {
            return Some(ch);
        }
    }
    None
}

fn replace_char_range_in(buf: &mut String, sel: (usize, usize), insert: &str) -> usize {
    let len = buf.chars().count();
    let s = sel.0.min(sel.1).min(len);
    let e = sel.0.max(sel.1).min(len);
    let bs = byte_index_of_char(buf, s);
    let be = byte_index_of_char(buf, e);
    buf.replace_range(bs..be, insert);
    s + insert.chars().count()
}

/// Pre-`TextEdit` smart typing interceptor for `(` / `)` / `"` and Backspace pair-delete.
///
/// Must be called BEFORE `TextEdit::show` when editing a formula (`ed.buf.starts_with('=')`).
/// Safely preserves exact event ordering even when multiple characters arrive in a single frame
/// (e.g. fast typing `SUM(`), and never interferes with IME composition, paste, cut, or shortcuts.
pub(crate) fn intercept_formula_smart_edit(
    ctx: &egui::Context,
    edit_id: egui::Id,
    ed: &mut EditState,
    ime_active: bool,
) -> SmartEditOutcome {
    if !ed.buf.starts_with('=') || ime_active {
        return SmartEditOutcome::default();
    }
    let has_focus = ctx.memory(|m| m.has_focus(edit_id)) || ed.focus_requested;
    if !has_focus {
        return SmartEditOutcome::default();
    }

    let can_intercept = ctx.input(|i| {
        let mut saw_trigger = false;
        for ev in &i.events {
            match ev {
                egui::Event::Ime(_) | egui::Event::Paste(_) | egui::Event::Cut => return false,
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if modifiers.command || modifiers.ctrl || modifiers.alt {
                        return false;
                    }
                    if matches!(
                        key,
                        egui::Key::ArrowLeft
                            | egui::Key::ArrowRight
                            | egui::Key::ArrowUp
                            | egui::Key::ArrowDown
                            | egui::Key::Home
                            | egui::Key::End
                            | egui::Key::Delete
                            | egui::Key::Enter
                            | egui::Key::Tab
                            | egui::Key::Escape
                    ) {
                        return false;
                    }
                    if is_plain_backspace(ev) {
                        saw_trigger = true;
                    }
                }
                _ => {
                    if smart_trigger_char(ev).is_some() {
                        saw_trigger = true;
                    }
                }
            }
        }
        saw_trigger
    });
    if !can_intercept {
        return SmartEditOutcome::default();
    }

    let buf_chars = ed.buf.chars().count();
    let (mut sel_a, mut sel_b) = if let Some(ov) = ed.caret_override {
        let c = ov.min(buf_chars);
        (c, c)
    } else if let Some(r) = egui::TextEdit::load_state(ctx, edit_id)
        .and_then(|st| st.cursor.char_range())
    {
        (r.primary.index.min(buf_chars), r.secondary.index.min(buf_chars))
    } else {
        let c = ed.caret.min(buf_chars);
        (c, c)
    };

    let mut outcome = SmartEditOutcome::default();
    ctx.input_mut(|input| {
        let events = std::mem::take(&mut input.events);
        let mut remaining = Vec::with_capacity(events.len());

        // Precompute whether any smart trigger appears at or after index `k`.
        let mut trigger_after = vec![false; events.len() + 1];
        for k in (0..events.len()).rev() {
            trigger_after[k] = trigger_after[k + 1]
                || smart_trigger_char(&events[k]).is_some()
                || is_plain_backspace(&events[k]);
        }

        for (idx, ev) in events.into_iter().enumerate() {
            if let Some(ch) = smart_trigger_char(&ev) {
                if let Some((new_buf, new_caret)) =
                    smart_handle_formula_char(&ed.buf, (sel_a, sel_b), ch)
                {
                    if new_buf != ed.buf {
                        ed.buf = new_buf;
                        outcome.buf_changed = true;
                    }
                    outcome.handled = true;
                    sel_a = new_caret;
                    sel_b = new_caret;
                    continue;
                }
                if outcome.handled || trigger_after[idx + 1] {
                    let mut s = [0u8; 4];
                    let ins = ch.encode_utf8(&mut s);
                    let nc = replace_char_range_in(&mut ed.buf, (sel_a, sel_b), ins);
                    sel_a = nc;
                    sel_b = nc;
                    outcome.handled = true;
                    outcome.buf_changed = true;
                    continue;
                }
                remaining.push(ev);
                continue;
            }

            if is_plain_backspace(&ev) {
                if sel_a == sel_b {
                    if let Some((new_buf, new_caret)) =
                        smart_handle_formula_backspace(&ed.buf, sel_a)
                    {
                        ed.buf = new_buf;
                        sel_a = new_caret;
                        sel_b = new_caret;
                        outcome.handled = true;
                        outcome.buf_changed = true;
                        continue;
                    }
                }
                if outcome.handled || trigger_after[idx + 1] {
                    let (lo, hi) = (sel_a.min(sel_b), sel_a.max(sel_b));
                    if lo < hi {
                        let nc = replace_char_range_in(&mut ed.buf, (lo, hi), "");
                        sel_a = nc;
                        sel_b = nc;
                        outcome.buf_changed = true;
                    } else if lo > 0 {
                        let nc = replace_char_range_in(&mut ed.buf, (lo - 1, lo), "");
                        sel_a = nc;
                        sel_b = nc;
                        outcome.buf_changed = true;
                    }
                    outcome.handled = true;
                    continue;
                }
                remaining.push(ev);
                continue;
            }

            if let egui::Event::Text(ref t) = ev
                && !t.is_empty()
                && !t.chars().any(|c| c.is_control())
                && (outcome.handled || trigger_after[idx + 1])
            {
                let nc = replace_char_range_in(&mut ed.buf, (sel_a, sel_b), t);
                sel_a = nc;
                sel_b = nc;
                outcome.handled = true;
                outcome.buf_changed = true;
                continue;
            }

            remaining.push(ev);
        }

        input.events = remaining;
    });

    if outcome.handled {
        let clamped = sel_a.min(ed.buf.chars().count());
        ed.caret = clamped;
        ed.caret_override = Some(clamped);
        sync_text_edit_cursor(ctx, edit_id, (clamped, clamped));
    }
    outcome
}

/// Returns the trimmed character span `(start_char, end_char)` of the `target_arg`-th (0-based)
/// argument inside the innermost catalog function call containing `caret_chars`.
/// Used when clicking a parameter name in the signature tooltip to select that argument.
pub(crate) fn formula_arg_char_span(
    buf: &str,
    caret_chars: usize,
    target_arg: usize,
) -> Option<(usize, usize)> {
    let open = formula_open_paren_at(buf, caret_chars)?;
    let bytes = buf.as_bytes();
    let mut i = open + 1;
    let mut depth = 1i32;
    let mut brace = 0i32;
    let mut bracket = 0i32;
    let mut in_str = false;
    let mut in_quote = false;
    let mut arg_start = i;
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut closed = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\''
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                bracket += 1;
            } else if b == b']' {
                bracket -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket += 1,
            b'{' => brace += 1,
            b'}' => brace = (brace - 1).max(0),
            b'(' if brace == 0 => depth += 1,
            b')' if brace == 0 => {
                depth -= 1;
                if depth == 0 {
                    spans.push((arg_start, i));
                    closed = true;
                    break;
                }
            }
            b',' if depth == 1 && brace == 0 => {
                spans.push((arg_start, i));
                arg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if !closed {
        spans.push((arg_start, bytes.len()));
    }
    let &(raw_s, raw_e) = spans.get(target_arg)?;
    let mut s = raw_s;
    let mut e = raw_e;
    while s < e && bytes[s].is_ascii_whitespace() {
        s += 1;
    }
    while e > s && bytes[e - 1].is_ascii_whitespace() {
        e -= 1;
    }
    let s_ch = buf[..s].chars().count();
    let e_ch = buf[..e].chars().count();
    Some((s_ch, e_ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_char_auto_pairs_and_type_over_parens_and_quotes() {
        // Auto-pair '('
        assert_eq!(
            smart_handle_formula_char("=SUM", (4, 4), '('),
            Some(("=SUM()".into(), 5))
        );
        // Auto-pair nested '(' before ')'
        assert_eq!(
            smart_handle_formula_char("=IF()", (4, 4), '('),
            Some(("=IF(())".into(), 5))
        );
        // Wrapping operand: do NOT auto-pair before A1
        assert_eq!(smart_handle_formula_char("=A1+B1", (1, 1), '('), None);
        // Selection wrapping
        assert_eq!(
            smart_handle_formula_char("=A1+B1", (1, 6), '('),
            Some(("=(A1+B1)".into(), 8))
        );
        // Type-over ')' when balanced
        assert_eq!(
            smart_handle_formula_char("=SUM(A1)", (7, 7), ')'),
            Some(("=SUM(A1)".into(), 8))
        );
        // Do NOT type-over ')' when parens are unclosed (missing outer ')')
        assert_eq!(
            smart_handle_formula_char("=IF(SUM(A1)", (10, 10), ')'),
            None
        );
        // Inside string literal: no auto-pair '(' or type-over ')'
        assert_eq!(
            smart_handle_formula_char("=IF(A1=\"abc\")", (11, 11), '('),
            None
        );
        // Quotes: auto-pair outside string, type-over closing quote
        assert_eq!(
            smart_handle_formula_char("=IF(A1=)", (7, 7), '"'),
            Some(("=IF(A1=\"\")".into(), 8))
        );
        assert_eq!(
            smart_handle_formula_char("=IF(A1=\"ok\")", (10, 10), '"'),
            Some(("=IF(A1=\"ok\")".into(), 11))
        );
        // Empty string: '"' then '"'
        assert_eq!(
            smart_handle_formula_char("=IF(A1=\"\")", (8, 8), '"'),
            Some(("=IF(A1=\"\")".into(), 9))
        );
        // Selection wrapping in quotes
        assert_eq!(
            smart_handle_formula_char("=IF(A1=OK)", (7, 9), '"'),
            Some(("=IF(A1=\"OK\")".into(), 11))
        );
        // Plain text (non-formula) is untouched
        assert_eq!(smart_handle_formula_char("hello", (5, 5), '('), None);
    }

    #[test]
    fn smart_backspace_deletes_empty_pairs_safely() {
        assert_eq!(
            smart_handle_formula_backspace("=SUM()", 5),
            Some(("=SUM".into(), 4))
        );
        assert_eq!(
            smart_handle_formula_backspace("=IF(SUM())", 8),
            Some(("=IF(SUM)".into(), 7))
        );
        // Unbalanced outer paren `=IF((|)` -> do not eat the closing paren belonging to IF
        assert_eq!(smart_handle_formula_backspace("=IF(()", 5), None);
        // Empty quotes
        assert_eq!(
            smart_handle_formula_backspace("=IF(A1=\"\")", 8),
            Some(("=IF(A1=)".into(), 7))
        );
        // Non-empty pair
        assert_eq!(smart_handle_formula_backspace("=SUM(A1)", 5), None);
        // Inside string literal: `="()"`
        assert_eq!(smart_handle_formula_backspace("=\"()\"", 3), None);
    }

    #[test]
    fn auto_close_formula_parens_respects_strings_quotes_and_brackets() {
        assert_eq!(auto_close_formula_parens("=SUM(A1:A10"), "=SUM(A1:A10)");
        assert_eq!(
            auto_close_formula_parens("=IF(SUM(A1:A3)>0, \"(\", 1"),
            "=IF(SUM(A1:A3)>0, \"(\", 1)"
        );
        assert_eq!(
            auto_close_formula_parens("=SUM('Sales (Q1'!A1:A5"),
            "=SUM('Sales (Q1'!A1:A5)"
        );
        assert_eq!(
            auto_close_formula_parens("=SUM(Table1[Col(A]"),
            "=SUM(Table1[Col(A])"
        );
        // Unclosed string literal: do not append ')'
        assert_eq!(auto_close_formula_parens("=IF(A1=\"(abc"), "=IF(A1=\"(abc");
        // Plain text: untouched
        assert_eq!(auto_close_formula_parens("note (draft"), "note (draft");
    }

    #[test]
    fn analyze_formula_parens_finds_active_pair_and_unmatched() {
        let a = analyze_formula_parens("=IF(SUM(A1:A5),1,0)", 8); // right after inner '('
        assert_eq!(a.active_pair, Some((7, 13)));
        assert!(a.unmatched.is_empty());

        let b = analyze_formula_parens("=IF(SUM(A1:A5),1,0)", 14); // right after inner ')'
        assert_eq!(b.active_pair, Some((7, 13)));

        let c = analyze_formula_parens("=SUM(A1:A5", 5);
        assert_eq!(c.active_pair, None);
        assert_eq!(c.unmatched, vec![4]);

        let d = analyze_formula_parens("=SUM(\"(\",A1))", 13);
        assert_eq!(d.unmatched, vec![12]);
        assert_eq!(d.pairs.len(), 1);
    }

    #[test]
    fn formula_arg_char_span_extracts_trimmed_arg_ranges() {
        let f = "=VLOOKUP( A1 , B1:D10 , 2 , FALSE )";
        assert_eq!(formula_arg_char_span(f, 10, 0), Some((10, 12))); // "A1"
        assert_eq!(formula_arg_char_span(f, 10, 1), Some((15, 21))); // "B1:D10"
        assert_eq!(formula_arg_char_span(f, 10, 2), Some((24, 25))); // "2"
        assert_eq!(formula_arg_char_span(f, 10, 3), Some((28, 33))); // "FALSE"
        assert_eq!(formula_arg_char_span(f, 10, 4), None);

        // Nested inner function call
        let nested = "=IF(SUM(A1:A3, B1)>0, \"是\", \"否\")";
        let pos_in_sum = nested.find("B1").unwrap();
        assert_eq!(formula_arg_char_span(nested, pos_in_sum, 0), Some((8, 13))); // "A1:A3"
        assert_eq!(formula_arg_char_span(nested, pos_in_sum, 1), Some((15, 17))); // "B1"
    }

    #[test]
    fn intercept_smart_edit_preserves_fast_typing_order() {
        let ctx = egui::Context::default();
        let edit_id = egui::Id::new("test_smart_edit");
        let mut ed = EditState::new("=".into());
        ed.caret = 1;
        ed.focus_requested = true;

        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Text("SUM".into()));
        raw.events.push(egui::Event::Text("(".into()));
        let mut outcome = SmartEditOutcome::default();
        let _ = ctx.run(raw, |ctx| {
            outcome = intercept_formula_smart_edit(ctx, edit_id, &mut ed, false);
        });
        assert!(outcome.handled);
        assert!(outcome.buf_changed);
        assert_eq!(ed.buf, "=SUM()");
        assert_eq!(ed.caret, 5);
    }
}
