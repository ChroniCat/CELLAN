//! BIFF8 DVal, Dv and DVParsedFormula (MS-XLS 2.4.95–96 and 2.5.198.9).
use crate::dv::{DataValidation, DvKind, DvOp, DvStyle};
use crate::xls_formula::{Compiler, DecodeContext, DecodeScratch, Externs, NameSpace};
use anyhow::{Result, anyhow, ensure};

pub(crate) const DVAL: u16 = 0x01b2;
pub(crate) const DV: u16 = 0x01be;

const KINDS: [DvKind; 8] = [
    DvKind::Any,
    DvKind::Whole,
    DvKind::Decimal,
    DvKind::List,
    DvKind::Date,
    DvKind::Time,
    DvKind::TextLength,
    DvKind::Custom,
];
const OPS: [DvOp; 8] = [
    DvOp::Between,
    DvOp::NotBetween,
    DvOp::Equal,
    DvOp::NotEqual,
    DvOp::Greater,
    DvOp::Less,
    DvOp::GreaterEq,
    DvOp::LessEq,
];
const STYLES: [DvStyle; 3] = [DvStyle::Stop, DvStyle::Warning, DvStyle::Information];
const MAX_RECORD: usize = 8224;
const XLSX_MAX_ROW: u32 = 1_048_575;
const XLSX_MAX_COL: u32 = 16_383;
const BIFF8_MAX_ROW: u32 = 65535;
const BIFF8_MAX_COL: u32 = 255;
const MAX_RANGES_PER_RECORD: usize = 432;
const MAX_DV_RECORDS: usize = 65534;
/// MS-XLS §2.4.95 DVal `fWNSCached` / `fCached` flag: transient cache state
/// emitted by Excel/WPS with no sheet-wide prompt UI state or pinned position.
const DVAL_FLAG_CACHED: u16 = 0x0004;

pub(crate) fn count(body: &[u8]) -> Option<u32> {
    // No sheet-wide prompt state (fWnClosed, fWnPinned, or reserved bits),
    // custom prompt position (xLeft, yTop), or associated dropdown OBJ.
    // Tolerate only the benign fWNSCached (0x0004) cache-state bit.
    if body.len() != 18 {
        return None;
    }
    let flags = u16::from_le_bytes([body[0], body[1]]);
    if flags & !DVAL_FLAG_CACHED != 0 || body[2..10] != [0; 8] || body[10..14] != [255; 4] {
        return None;
    }
    let n = u32::from_le_bytes(body[14..18].try_into().ok()?);
    (n <= 65534).then_some(n)
}

#[derive(Default)]
pub(crate) struct Collection {
    seen: bool,
    remaining: u32,
}

impl Collection {
    /// A worksheet can contain one header followed by exactly its declared rules.
    pub(crate) fn observe(&mut self, tag: u16, body: &[u8]) -> bool {
        match tag {
            DVAL => {
                let valid = !self.seen;
                self.seen = true;
                let n = valid.then(|| count(body)).flatten();
                self.remaining = n.unwrap_or(0);
                n.is_some()
            }
            DV if self.remaining != 0 => {
                self.remaining -= 1;
                true
            }
            DV => false,
            _ => std::mem::take(&mut self.remaining) == 0,
        }
    }
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, rest) = input.split_at_checked(n)?;
    *input = rest;
    Some(head)
}

fn word(input: &mut &[u8]) -> Option<u16> {
    Some(u16::from_le_bytes(take(input, 2)?.try_into().ok()?))
}

fn string_units(input: &mut &[u8], len: usize) -> Option<String> {
    match take(input, 1)?[0] {
        0 => Some(take(input, len)?.iter().copied().map(char::from).collect()),
        1 => {
            let units = take(input, len * 2)?
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]));
            char::decode_utf16(units)
                .collect::<Result<String, _>>()
                .ok()
        }
        _ => None,
    }
}

fn field(input: &mut &[u8], limit: usize) -> Option<String> {
    let len = usize::from(word(input)?);
    if len > limit {
        return None;
    }
    let value = string_units(input, len)?;
    if value == "\0" {
        return Some(String::new());
    }
    (!value.contains('\0')).then_some(value)
}

struct Record<'a> {
    flags: u32,
    messages: [String; 4],
    formulas: [&'a [u8]; 2],
    ranges: &'a [u8],
}

fn parts(mut body: &[u8]) -> Option<Record<'_>> {
    if body.len() > MAX_RECORD {
        return None;
    }
    let flags = u32::from_le_bytes(take(&mut body, 4)?.try_into().ok()?);
    let messages = [
        field(&mut body, 32)?,
        field(&mut body, 32)?,
        field(&mut body, 255)?,
        field(&mut body, 225)?,
    ];
    let mut formula = || {
        let len = usize::from(word(&mut body)?);
        take(&mut body, 2)?; // unused word has no prescribed value
        take(&mut body, len)
    };
    let formulas = [formula()?, formula()?];
    let n = usize::from(word(&mut body)?);
    if !(1..=432).contains(&n) || body.len() != n * 8 {
        return None;
    }
    Some(Record {
        flags,
        messages,
        formulas,
        ranges: body,
    })
}

pub(crate) fn formula_tokens(body: &[u8]) -> Option<[&[u8]; 2]> {
    Some(parts(body)?.formulas)
}

fn literal(tokens: &[u8]) -> Option<String> {
    let mut rest = tokens;
    if take(&mut rest, 1)? != [0x17] {
        return None;
    }
    let n = usize::from(take(&mut rest, 1)?[0]);
    let text = string_units(&mut rest, n)?;
    // An embedded comma in a choice cannot be represented by the model's CSV list.
    if !rest.is_empty() || text.contains([',', '，']) {
        return None;
    }
    // The record keeps a quote as one character; the formula text doubles it.
    Some(crate::dv::quoted_inline_list(&text.replace('\0', ",")))
}

fn needs_two(kind: DvKind, op: DvOp) -> bool {
    !matches!(kind, DvKind::Any | DvKind::List | DvKind::Custom) && op.needs_pair()
}

fn ranges(bytes: &[u8]) -> Option<Vec<(u32, u32, u32, u32)>> {
    bytes
        .chunks_exact(8)
        .map(|mut chunk| {
            let (r1, r2, c1, c2) = (
                word(&mut chunk)?,
                word(&mut chunk)?,
                word(&mut chunk)?,
                word(&mut chunk)?,
            );
            (r1 <= r2 && c1 <= c2 && c2 <= 255)
                .then(|| (r1.into(), c1.into(), r2.into(), c2.into()))
        })
        .collect()
}

// Accept only token families whose rendering and recompilation are supported by this
// engine in DVParsedFormula. This also bounds the operands walked during relocation.
fn token_len(buf: &[u8], list: bool, entire_length: usize) -> Option<usize> {
    let byte = *buf.first()?;
    let op = if (0x20..=0x7f).contains(&byte) {
        (byte & 31) | 32
    } else {
        byte
    };
    let len = match op {
        0x03..=0x0e | 0x11..=0x16 => 1,
        0x17 => {
            3 + usize::from(*buf.get(1)?)
                * match buf.get(2)? {
                    0 => 1,
                    1 => 2,
                    _ => return None,
                }
        }
        0x19 if matches!(buf.get(1)?, 1 | 2 | 8 | 16 | 32 | 64) => 4,
        0x1c | 0x1d => 2,
        0x1e | 0x21 => 3,
        0x1f => 9,
        0x22 => 4,
        0x23 | 0x24 | 0x2c => 5,
        0x25 | 0x2d if list || entire_length != 9 => 9,
        0x3b if list && entire_length == 11 => 11,
        _ => return None,
    };
    (buf.len() >= len).then_some(len)
}

fn tokens_supported(mut tokens: &[u8], list: bool) -> bool {
    if crate::office_compat::rgce_is_passive(tokens) != Some(true) {
        return false;
    }
    let len = tokens.len();
    let mut root = None;
    while !tokens.is_empty() {
        let Some(n) = token_len(tokens, list, len) else {
            return false;
        };
        let token = tokens[0];
        if (0x20..0x80).contains(&token)
            && token & 31 == 2
            && u16::from_le_bytes([tokens[2], tokens[3]]) == 255
        {
            return false; // A user-defined function cannot be reconstructed locally.
        }
        if token >= 0x20 && token & 31 == 27 {
            // The same-sheet PtgAreaN supports relative rows and columns. Cross-sheet
            // lists use a single PtgArea3d; we currently represent absolute 3-D lists.
            if tokens[8] & 0xc0 != 0 || tokens[10] & 0xc0 != 0 {
                return false;
            }
        }
        if token != 0x15 && token != 0x19 {
            root = Some(token);
        }
        tokens = &tokens[n..];
    }
    // For a nonliteral list the top-level expression supplies a reference.
    !list || matches!(root, Some(0x21..=0x25 | 0x2c | 0x2d | 0x3b))
}

impl Record<'_> {
    fn rule(&self) -> Option<DataValidation> {
        let flags = self.flags;
        // The model has no IME mode (bits 10–17). Do not erase one on write.
        if flags & 0xff03_fc00 != 0 {
            return None;
        }
        let kind = *KINDS.get((flags & 15) as usize)?;
        let op = *OPS.get(((flags >> 20) & 15) as usize)?;
        let error_style = *STYLES.get(((flags >> 4) & 7) as usize)?;
        let list = kind == DvKind::List;
        let [first, second] = self.formulas;
        if (kind == DvKind::Any) != first.is_empty() || needs_two(kind, op) == second.is_empty() {
            return None;
        }
        let f1 = if list && flags & 0x80 != 0 {
            literal(first)?
        } else {
            if !tokens_supported(first, list) {
                return None;
            }
            String::new()
        };
        if !tokens_supported(second, false) {
            return None;
        }
        let [prompt_title, error_title, prompt_msg, error_msg] = self.messages.clone();
        Some(DataValidation {
            ranges: ranges(self.ranges)?,
            kind,
            op,
            f1,
            f2: String::new(),
            allow_blank: flags & (1 << 8) != 0,
            show_dropdown: flags & (1 << 9) == 0,
            multi_select: false,
            pill_style: false,
            option_colors: Vec::new(),
            cascade_clear: false,
            error_style,
            show_prompt: flags & (1 << 18) != 0,
            show_error: flags & (1 << 19) != 0,
            prompt_title,
            error_title,
            prompt_msg,
            error_msg,
        })
    }
}

pub(crate) fn modeled_record(tag: u16, body: &[u8]) -> bool {
    match tag {
        DVAL => count(body).is_some(),
        DV => parts(body).and_then(|p| p.rule()).is_some(),
        _ => false,
    }
}

pub(crate) fn decode(
    body: &[u8],
    ctx: &DecodeContext,
    scratch: &mut DecodeScratch,
) -> Option<DataValidation> {
    let data = parts(body)?;
    let mut rule = data.rule()?;
    let (r, c, _, _) = rule.ranges[0];
    let decode = |tokens: &[u8], scratch: &mut DecodeScratch| {
        if tokens.is_empty() {
            return Some(String::new());
        }
        // A cross-sheet list can only refer to a worksheet in the current workbook.
        if tokens.first().is_some_and(|op| op & 31 == 27) {
            let xti = ctx
                .extern_sheets
                .get(usize::from(u16::from_le_bytes([tokens[1], tokens[2]])))?;
            if !matches!(
                ctx.supbooks.get(usize::from(xti.supbook)),
                Some(crate::xls_formula::DecodedSupBook::SelfBook)
            ) || xti.first_sheet != xti.last_sheet
                || xti.first_sheet < 0
                || xti.first_sheet as usize >= ctx.sheets.len()
            {
                return None;
            }
        }
        let text = ctx.decode_rgce(tokens, &[], (r, c), None, scratch).ok()?;
        let text = text.strip_prefix('=')?;
        crate::formula::parse(text).ok()?;
        Some(text.to_owned())
    };
    if rule.f1.is_empty() {
        rule.f1 = decode(data.formulas[0], scratch)?;
    }
    rule.f2 = decode(data.formulas[1], scratch)?;
    Some(rule)
}

fn put_chars(out: &mut Vec<u8>, text: &str) {
    let wide = text.chars().any(|ch| u32::from(ch) > 255);
    out.push(u8::from(wide));
    if wide {
        out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    } else {
        out.extend(text.chars().map(|ch| ch as u8));
    }
}

fn put_field(out: &mut Vec<u8>, text: &str, limit: usize) -> Result<()> {
    ensure!(!text.contains('\0'), "验证提示含空字符");
    let text = if text.is_empty() { "\0" } else { text };
    let n = text.encode_utf16().count();
    ensure!(n <= limit, "验证提示超过 .xls 长度上限");
    out.extend_from_slice(&(n as u16).to_le_bytes());
    put_chars(out, text);
    Ok(())
}

// DV stores relative references as offsets from the first range's top-left cell.
fn relative_refs(bytes: &mut [u8], origin: (u32, u32), list: bool) -> Result<()> {
    let total = bytes.len();
    let mut rest = bytes;
    while !rest.is_empty() {
        let len = token_len(rest, list, total)
            .ok_or_else(|| anyhow!("数据验证含 BIFF8 不支持的公式记号"))?;
        let (token, after) = rest.split_at_mut(len);
        rest = after;
        let n = match token[0] & 31 {
            4 if token[0] >= 32 => 1,
            5 if token[0] >= 32 => 2,
            _ => continue,
        };
        if (0..n).all(|i| token[1 + 2 * n + 2 * i + 1] & 0xc0 == 0) {
            continue;
        }
        token[0] += 8; // ptgRefN or ptgAreaN, retaining the operand class.
        for i in 0..n {
            let row = 1 + 2 * i;
            let col = 1 + 2 * n + 2 * i;
            let flags = token[col + 1];
            if flags & 0x80 != 0 {
                let relative =
                    u16::from_le_bytes([token[row], token[row + 1]]).wrapping_sub(origin.0 as u16);
                token[row..row + 2].copy_from_slice(&relative.to_le_bytes());
            }
            if flags & 0x40 != 0 {
                token[col] = token[col].wrapping_sub(origin.1 as u8);
            }
        }
    }
    Ok(())
}

fn compile(
    text: &str,
    list: bool,
    compiler: &mut Compiler<'_>,
) -> Result<Vec<u8>> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let expr = crate::formula::parse(text.trim().trim_start_matches('='))
        .map_err(|e| anyhow!("数据验证公式解析失败: {e:?}"))?;
    compiler.extra.clear();
    let tokens = if list {
        compiler.compile_ref(&expr)?
    } else {
        compiler.compile(&expr)?
    };
    ensure!(
        compiler.extra.is_empty() && tokens_supported(&tokens, list),
        "数据验证公式不能无损写入 BIFF8"
    );
    if tokens.first().is_some_and(|op| op & 31 == 27) {
        let ixti = usize::from(u16::from_le_bytes([tokens[1], tokens[2]]));
        ensure!(
            compiler
                .externs
                .entries
                .get(ixti)
                .is_some_and(|&(book, first, last)| book == 0 && first == last),
            "数据验证区域须位于同一工作簿内的一张工作表"
        );
    }
    Ok(tokens)
}

fn biff8_range((r1, c1, r2, c2): (u32, u32, u32, u32)) -> Result<(u32, u32, u32, u32)> {
    ensure!(r1 <= r2 && c1 <= c2, "数据验证区域坐标无效");
    let c2 = if c1 <= BIFF8_MAX_COL && c2 == XLSX_MAX_COL {
        BIFF8_MAX_COL
    } else {
        c2
    };
    let r2 = if r1 <= BIFF8_MAX_ROW && r2 == XLSX_MAX_ROW {
        BIFF8_MAX_ROW
    } else {
        r2
    };
    ensure!(
        r1 <= BIFF8_MAX_ROW && r2 <= BIFF8_MAX_ROW && c1 <= BIFF8_MAX_COL && c2 <= BIFF8_MAX_COL,
        "数据验证区域超出 .xls 范围（上限 65536 行 × 256 列）"
    );
    Ok((r1, c1, r2, c2))
}

fn encode_rule(
    rule: &DataValidation,
    compiler: &mut Compiler<'_>,
    out: &mut Vec<Vec<u8>>,
    remaining_budget: usize,
) -> Result<()> {
    ensure!(!rule.multi_select, "数据验证多选模式无法写入 .xls");
    ensure!(
        !rule.pill_style && rule.option_colors.is_empty() && !rule.cascade_clear,
        "数据验证选项标签或联动自动清空设置无法写入 .xls，请另存为 .xlsx"
    );
    ensure!(!rule.ranges.is_empty(), "数据验证区域为空，无法写入 .xls");
    let norm_ranges: Vec<(u32, u32, u32, u32)> = rule
        .ranges
        .iter()
        .copied()
        .map(biff8_range)
        .collect::<Result<_>>()?;
    let mut flags = KINDS.iter().position(|k| *k == rule.kind).unwrap() as u32
        | (OPS.iter().position(|op| *op == rule.op).unwrap() as u32) << 20
        | (STYLES.iter().position(|s| *s == rule.error_style).unwrap() as u32) << 4
        | u32::from(rule.allow_blank) << 8
        | u32::from(!rule.show_dropdown) << 9
        | u32::from(rule.show_prompt) << 18
        | u32::from(rule.show_error) << 19;
    let list = rule.kind == DvKind::List;
    let (f1, f2) = if rule.has_literal_duplicate_check() {
        (rule.f2.as_str(), "")
    } else {
        (rule.f1.as_str(), rule.f2.as_str())
    };
    ensure!(
        (rule.kind == DvKind::Any) == f1.is_empty()
            && needs_two(rule.kind, rule.op) != f2.is_empty(),
        "数据验证公式数量有误"
    );
    let choices = list
        .then(|| crate::dv::inline_list_literal(&rule.f1))
        .flatten();
    let first = if let Some(items) = &choices {
        ensure!(
            !items.contains('\0'),
            "数据验证字面量列表含不可重建的字符"
        );
        let text = items.replace([',', '，'], "\0");
        let len = u8::try_from(text.encode_utf16().count())
            .map_err(|_| anyhow!("数据验证内联序列超过 .xls 255 字符上限"))?;
        let mut token = vec![0x17, len];
        put_chars(&mut token, &text);
        flags |= 0x80;
        token
    } else {
        compile(f1, list, compiler)?
    };
    let second = compile(f2, false, compiler)?;
    let mut prefix = flags.to_le_bytes().to_vec();
    for (text, limit) in [
        (&rule.prompt_title, 32),
        (&rule.error_title, 32),
        (&rule.prompt_msg, 255),
        (&rule.error_msg, 225),
    ] {
        put_field(&mut prefix, text, limit)?;
    }
    // Preserve the unshifted tokens until the first range of each DV record is known.
    let mut append_formula = |tokens: &[u8]| -> Result<std::ops::Range<usize>> {
        let len = u16::try_from(tokens.len())
            .map_err(|_| anyhow!("数据验证公式超过 .xls 长度上限"))?;
        prefix.extend_from_slice(&len.to_le_bytes());
        prefix.extend_from_slice(&[0; 2]);
        let start = prefix.len();
        prefix.extend_from_slice(tokens);
        Ok(start..prefix.len())
    };
    let first_span = append_formula(&first)?;
    let second_span = append_formula(&second)?;
    let avail = MAX_RECORD
        .checked_sub(prefix.len() + 2)
        .ok_or_else(|| anyhow!("数据验证记录超过 .xls 长度上限"))?;
    let max_ranges = (avail / 8).min(MAX_RANGES_PER_RECORD);
    ensure!(max_ranges >= 1, "数据验证记录超过 .xls 长度上限");
    let needed = norm_ranges.len().div_ceil(max_ranges);
    ensure!(needed <= remaining_budget, "数据验证规则数量超出 .xls 上限");
    for chunk in norm_ranges.chunks(max_ranges) {
        let mut body = Vec::with_capacity(prefix.len() + 2 + chunk.len() * 8);
        body.extend_from_slice(&prefix);
        // The decoder rebases each record at its own first area. CELLAN evaluates
        // every disjoint area with the same A1 formula (see dv::range_anchor).
        let origin = (chunk[0].0, chunk[0].1);
        if choices.is_none() {
            relative_refs(&mut body[first_span.clone()], origin, list)?;
        }
        relative_refs(&mut body[second_span.clone()], origin, false)?;
        body.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        for &(r1, c1, r2, c2) in chunk {
            for n in [r1, r2, c1, c2] {
                body.extend_from_slice(&(n as u16).to_le_bytes());
            }
        }
        ensure!(body.len() <= MAX_RECORD, "数据验证记录超过 .xls 长度上限");
        out.push(body);
    }
    Ok(())
}

pub(crate) fn write(
    rules: &[DataValidation],
    compiler: &mut Compiler<'_>,
    mut record: impl FnMut(u16, &[u8]),
) -> Result<()> {
    if rules.is_empty() {
        return Ok(());
    }
    let mut encoded = Vec::with_capacity(rules.len());
    for rule in rules {
        let remaining = MAX_DV_RECORDS.saturating_sub(encoded.len());
        encode_rule(rule, compiler, &mut encoded, remaining)?;
    }
    ensure!(encoded.len() <= MAX_DV_RECORDS, "数据验证规则数量超出 .xls 上限");
    let mut header = [0; 18];
    header[10..14].fill(255);
    header[14..].copy_from_slice(&(encoded.len() as u32).to_le_bytes());
    record(DVAL, &header);
    for body in &encoded {
        record(DV, body);
    }
    Ok(())
}

pub(crate) fn can_write(book: &crate::model::Workbook) -> bool {
    if book.sheets.iter().all(|s| s.dv.is_empty()) {
        return true;
    }
    let sheets: Vec<_> = book.sheets.iter().map(|s| s.name.clone()).collect();
    let mut names = NameSpace::default();
    for (name, scope, _) in &book.names {
        names.push_user(name.clone(), *scope);
    }
    let mut externs = Externs::default();
    book.sheets.iter().enumerate().all(|(cur_sheet, sheet)| {
        let mut compiler = Compiler {
            sheets: &sheets,
            cur_sheet,
            names: &mut names,
            externs: &mut externs,
            books: &[],
            extra: Vec::new(),
        };
        write(&sheet.dv, &mut compiler, |_, _| {}).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dval_body(flags: u16, x_left: u32, y_top: u32, id_obj: u32, cdv: u32) -> [u8; 18] {
        let mut body = [0u8; 18];
        body[0..2].copy_from_slice(&flags.to_le_bytes());
        body[2..6].copy_from_slice(&x_left.to_le_bytes());
        body[6..10].copy_from_slice(&y_top.to_le_bytes());
        body[10..14].copy_from_slice(&id_obj.to_le_bytes());
        body[14..18].copy_from_slice(&cdv.to_le_bytes());
        body
    }

    #[test]
    fn dval_count_accepts_zero_and_cached_flag_only() {
        for flags in [0x0000, DVAL_FLAG_CACHED] {
            for cdv in [0, 1, 2, 65534] {
                let body = dval_body(flags, 0, 0, u32::MAX, cdv);
                assert_eq!(count(&body), Some(cdv), "flags=0x{flags:04x}, cdv={cdv}");
                assert!(modeled_record(DVAL, &body));
            }
            let overflow = dval_body(flags, 0, 0, u32::MAX, 65535);
            assert_eq!(count(&overflow), None);
            assert!(!modeled_record(DVAL, &overflow));
        }
    }

    #[test]
    fn dval_count_rejects_ui_flags_reserved_bits_position_obj_and_bad_len() {
        for bad_flags in [
            0x0001, // fWnClosed
            0x0002, // fWnPinned
            0x0003, // fWnClosed | fWnPinned
            0x0005, // fWnClosed | fWNSCached
            0x0006, // fWnPinned | fWNSCached
            0x0007, // all three
            0x0008, // reserved bit 3
            0x0010, // reserved bit 4
            0x0100, // high-byte reserved bit
            0x0400, // wrong byte order for 0x0004
            0x8000, // high-byte reserved bit
        ] {
            let body = dval_body(bad_flags, 0, 0, u32::MAX, 1);
            assert_eq!(count(&body), None, "flags=0x{bad_flags:04x} must be rejected");
            assert!(!modeled_record(DVAL, &body));
        }

        for flags in [0x0000, DVAL_FLAG_CACHED] {
            for (x_left, y_top, id_obj) in [
                (1, 0, u32::MAX),
                (0, 1, u32::MAX),
                (100, 200, u32::MAX),
                (0, 0, 0),
                (0, 0, 1),
                (0, 0, u32::MAX - 1),
            ] {
                let body = dval_body(flags, x_left, y_top, id_obj, 1);
                assert_eq!(
                    count(&body),
                    None,
                    "flags=0x{flags:04x} x={x_left} y={y_top} id_obj=0x{id_obj:08x} must be rejected"
                );
                assert!(!modeled_record(DVAL, &body));
            }
        }

        assert_eq!(count(&[]), None);
        assert_eq!(count(&[0; 17]), None);
        assert_eq!(count(&[0; 19]), None);
    }

    #[test]
    fn dval_collection_tracks_cached_flag_header_and_rules() {
        let header = dval_body(DVAL_FLAG_CACHED, 0, 0, u32::MAX, 2);
        let mut col = Collection::default();
        assert!(col.observe(DVAL, &header));
        assert!(col.observe(DV, &[]));
        assert!(col.observe(DV, &[]));
        // Trailing EOF closes the collection cleanly.
        assert!(col.observe(0x000a, &[]));
        // A second DVAL or stray DV in the same worksheet is rejected.
        assert!(!col.observe(DVAL, &header));
        assert!(!col.observe(DV, &[]));
    }

    fn test_write(rules: &[DataValidation]) -> Result<Vec<(u16, Vec<u8>)>> {
        let sheets = vec!["Sheet1".to_string()];
        let mut names = NameSpace::default();
        let mut externs = Externs::default();
        let mut compiler = Compiler {
            sheets: &sheets,
            cur_sheet: 0,
            names: &mut names,
            externs: &mut externs,
            books: &[],
            extra: Vec::new(),
        };
        let mut out = Vec::new();
        write(rules, &mut compiler, |id, body| out.push((id, body.to_vec())))?;
        Ok(out)
    }

    #[test]
    fn biff8_clamps_whole_column_and_tail_ranges_and_rejects_true_overflows() {
        let ok = DataValidation {
            ranges: vec![
                (0, 14, 1_048_575, 14),
                (12, 14, 1_048_575, 14),
                (11, 0, 11, 16_383),
                (11, 14, 11, 16_383),
                (0, 0, 1_048_575, 16_383),
            ],
            kind: DvKind::List,
            f1: r#""普通常规,普通常规1""#.into(),
            ..Default::default()
        };
        let recs = test_write(&[ok]).expect("whole-col/row/sheet and tail ranges should clamp cleanly");
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].0, DVAL);
        assert_eq!(count(&recs[0].1), Some(1));
        assert_eq!(recs[1].0, DV);
        let parsed = parts(&recs[1].1).unwrap();
        assert_eq!(
            ranges(parsed.ranges).unwrap(),
            vec![
                (0, 14, 65535, 14),
                (12, 14, 65535, 14),
                (11, 0, 11, 255),
                (11, 14, 11, 255),
                (0, 0, 65535, 255),
            ]
        );

        for bad_range in [
            (65536, 0, 1_048_575, 0),
            (0, 0, 70_000, 0),
            (0, 0, 1_048_575, 256),
            (0, 256, 10, 256),
            (0, 0, 10, 300),
            (65536, 0, 65536, 16_383),
            (0, 0, 70_000, 16_383),
            (0, 256, 1_048_575, 16_383),
        ] {
            let bad = DataValidation {
                ranges: vec![bad_range],
                kind: DvKind::List,
                f1: r#""A,B""#.into(),
                ..Default::default()
            };
            let err = test_write(&[bad]).unwrap_err().to_string();
            assert!(
                err.contains("超出 .xls 范围"),
                "expected Chinese range error for {bad_range:?}, got: {err}"
            );
        }
    }

    #[test]
    fn biff8_splits_over_432_ranges_and_reports_chinese_errors_on_255_char_limit() {
        let many_ranges: Vec<(u32, u32, u32, u32)> = (0..900u32).map(|i| (i * 2, 14, i * 2, 14)).collect();
        let rule = DataValidation {
            ranges: many_ranges.clone(),
            kind: DvKind::List,
            f1: r#""普通常规""#.into(),
            ..Default::default()
        };
        let recs = test_write(&[rule]).expect("900 ranges should split across 3 DV records");
        assert_eq!(recs[0].0, DVAL);
        assert_eq!(count(&recs[0].1), Some(3));
        assert_eq!(recs.len(), 4);
        let mut decoded_ranges = Vec::new();
        for (tag, body) in &recs[1..] {
            assert_eq!(*tag, DV);
            let p = parts(body).unwrap();
            let rs = ranges(p.ranges).unwrap();
            assert!(rs.len() <= 432);
            decoded_ranges.extend(rs);
        }
        assert_eq!(decoded_ranges, many_ranges);

        let too_long = format!("\"{}\"", "甲".repeat(256));
        let over_list = DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: DvKind::List,
            f1: too_long,
            ..Default::default()
        };
        let err = test_write(&[over_list]).unwrap_err().to_string();
        assert!(
            err.contains("超过 .xls 255 字符上限"),
            "expected Chinese 255-char error, got: {err}"
        );
    }
}
