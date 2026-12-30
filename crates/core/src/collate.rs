//! 中文本地化排序键：交给系统的 zh-CN 排序规则（拼音序），而不是按 Unicode 码位。
//!
//! Excel 在中文 Windows 上默认按拼音排姓名；我们自己按字典序排会和它不一致。
//! 这里用 `LCMapStringEx(LOCALE_NAME / LCMAP_SORTKEY)` 生成可逐字节比较的排序键，
//! 由 Windows 的语言排序表决定顺序。非 Windows 平台退化为码位序。

use crate::sort_filter::{FxHashMap, data_pool};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Per-pass deduplicating cache for `zh-CN` sort keys so repeated text values in a
/// column invoke `LCMapStringEx` only once per distinct string.
#[derive(Default)]
pub struct SortKeyCache {
    map: FxHashMap<String, Box<[u8]>>,
}

impl SortKeyCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            map: FxHashMap::with_capacity_and_hasher(cap, Default::default()),
        }
    }

    #[inline]
    pub fn get_or_compute(&mut self, s: &str) -> &[u8] {
        if let Some(existing) = self.map.get(s) {
            let ptr: *const [u8] = existing.as_ref();
            // Safety: `self.map` is not mutated on the hit branch; lifetime ties to `&mut self`.
            return unsafe { &*ptr };
        }
        let k = sort_key(s).into_boxed_slice();
        self.map.insert(s.to_owned(), k);
        &self.map[s]
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
enum AsciiWeight {
    Normal { primary: [u8; 2], case_w: u8 },
    Special { weight: [u8; 2] },
    Fallback,
}

#[cfg(windows)]
struct AsciiSortTable {
    entries: [AsciiWeight; 128],
}

#[cfg(windows)]
impl AsciiSortTable {
    #[inline]
    fn write_into(&self, bytes: &[u8], ignore_case: bool, out: &mut Vec<u8>) -> bool {
        if bytes.is_empty() {
            return true;
        }
        if bytes.len() > 4096 {
            return false;
        }
        // Fast stack-buffered path for typical strings (<= 60 bytes):
        // Each byte emits at most 3 bytes (Normal: 2 primary + 1 case) or 4 bytes (Special),
        // plus 5 separator/terminator bytes -> max 60 * 4 + 5 = 245 <= 256.
        if bytes.len() <= 60 {
            let mut buf = [0u8; 256];
            let mut wp = 0usize;
            let mut non_special: u16 = 0;
            let mut last_cased: u16 = 0;
            let mut has_special = false;
            for &b in bytes {
                if b >= 128 {
                    return false;
                }
                match self.entries[b as usize] {
                    AsciiWeight::Normal { primary, case_w } => {
                        buf[wp] = primary[0];
                        buf[wp + 1] = primary[1];
                        wp += 2;
                        non_special += 1;
                        if !ignore_case && case_w != 0x02 {
                            last_cased = non_special;
                        }
                    }
                    AsciiWeight::Special { .. } => {
                        has_special = true;
                    }
                    AsciiWeight::Fallback => {
                        return false;
                    }
                }
            }
            buf[wp] = 0x01;
            buf[wp + 1] = 0x01;
            wp += 2;
            if last_cased > 0 {
                let mut emitted: u16 = 0;
                for &b in bytes {
                    if let AsciiWeight::Normal { case_w, .. } = self.entries[b as usize] {
                        buf[wp] = case_w;
                        wp += 1;
                        emitted += 1;
                        if emitted == last_cased {
                            break;
                        }
                    }
                }
            }
            buf[wp] = 0x01;
            buf[wp + 1] = 0x01;
            wp += 2;
            if has_special {
                let mut pos: u16 = 0;
                for &b in bytes {
                    match self.entries[b as usize] {
                        AsciiWeight::Normal { .. } => {
                            pos += 1;
                        }
                        AsciiWeight::Special { weight } => {
                            let inv = 0xFFFFu16 - pos;
                            let hi_lo = inv.to_be_bytes();
                            buf[wp] = hi_lo[0];
                            buf[wp + 1] = hi_lo[1];
                            buf[wp + 2] = weight[0];
                            buf[wp + 3] = weight[1];
                            wp += 4;
                        }
                        AsciiWeight::Fallback => unreachable!(),
                    }
                }
            }
            buf[wp] = 0x00;
            wp += 1;
            out.extend_from_slice(&buf[..wp]);
            return true;
        }
        let start_len = out.len();
        out.reserve(bytes.len() * 2 + 5);
        let mut non_special: u16 = 0;
        let mut last_cased: u16 = 0;
        let mut has_special = false;
        for &b in bytes {
            if b >= 128 {
                out.truncate(start_len);
                return false;
            }
            match self.entries[b as usize] {
                AsciiWeight::Normal { primary, case_w } => {
                    out.push(primary[0]);
                    out.push(primary[1]);
                    non_special += 1;
                    if !ignore_case && case_w != 0x02 {
                        last_cased = non_special;
                    }
                }
                AsciiWeight::Special { .. } => {
                    has_special = true;
                }
                AsciiWeight::Fallback => {
                    out.truncate(start_len);
                    return false;
                }
            }
        }
        // End of primary + empty diacritic section
        out.push(0x01);
        out.push(0x01);
        // Case section (trimmed of trailing default 0x02 weights)
        if last_cased > 0 {
            out.reserve(last_cased as usize + 3);
            let mut emitted: u16 = 0;
            for &b in bytes {
                if let AsciiWeight::Normal { case_w, .. } = self.entries[b as usize] {
                    out.push(case_w);
                    emitted += 1;
                    if emitted == last_cased {
                        break;
                    }
                }
            }
        }
        // End of case + empty extra section
        out.push(0x01);
        out.push(0x01);
        // Special weights section (hyphens, apostrophes, control chars)
        if has_special {
            let mut pos: u16 = 0;
            for &b in bytes {
                match self.entries[b as usize] {
                    AsciiWeight::Normal { .. } => {
                        pos += 1;
                    }
                    AsciiWeight::Special { weight } => {
                        let inv = 0xFFFFu16 - pos;
                        let hi_lo = inv.to_be_bytes();
                        out.extend_from_slice(&[hi_lo[0], hi_lo[1], weight[0], weight[1]]);
                    }
                    AsciiWeight::Fallback => unreachable!(),
                }
            }
        }
        out.push(0x00);
        true
    }
}

#[cfg(windows)]
fn ascii_sort_table() -> Option<&'static AsciiSortTable> {
    static TABLE: std::sync::OnceLock<Option<AsciiSortTable>> = std::sync::OnceLock::new();
    TABLE
        .get_or_init(|| {
            use windows_sys::Win32::Globalization::NORM_IGNORECASE;
            let mut entries = [AsciiWeight::Fallback; 128];
            let mut scratch = Vec::with_capacity(32);
            for b in 1u8..128u8 {
                let s = [b];
                let s_str = std::str::from_utf8(&s).ok()?;
                scratch.clear();
                if !win_sort_key_into(s_str, 0, &mut scratch) {
                    continue;
                }
                entries[b as usize] = match scratch.as_slice() {
                    [p0, p1, 0x01, 0x01, 0x01, 0x01, 0x00] if *p0 > 1 && *p1 > 1 => {
                        AsciiWeight::Normal {
                            primary: [*p0, *p1],
                            case_w: 0x02,
                        }
                    }
                    [p0, p1, 0x01, 0x01, cw, 0x01, 0x01, 0x00]
                        if *p0 > 1 && *p1 > 1 && *cw > 1 =>
                    {
                        AsciiWeight::Normal {
                            primary: [*p0, *p1],
                            case_w: *cw,
                        }
                    }
                    [0x01, 0x01, 0x01, 0x01, 0xFF, 0xFF, w0, w1, 0x00] => {
                        AsciiWeight::Special { weight: [*w0, *w1] }
                    }
                    _ => AsciiWeight::Fallback,
                };
            }
            let table = AsciiSortTable { entries };
            // Self-verify exact byte-for-byte equivalence against OS `LCMapStringEx`
            // on mixed case, digits, and special punctuation before enabling.
            for (sample, flags) in [
                ("aA-B", 0u32),
                ("A-bC", 0u32),
                ("ORD-000001", 0u32),
                ("a'-b", 0u32),
                ("aA-B", NORM_IGNORECASE),
            ] {
                let mut expected = Vec::new();
                let mut got = Vec::new();
                if !win_sort_key_into(sample, flags, &mut expected)
                    || !table.write_into(sample.as_bytes(), flags != 0, &mut got)
                    || expected != got
                {
                    return None;
                }
            }
            Some(table)
        })
        .as_ref()
}

/// Write `zh-CN` sort key bytes for `s` directly into `out` without intermediate allocations.
#[inline]
pub(crate) fn write_sort_key_into(s: &str, out: &mut Vec<u8>) {
    if s.is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        if s.is_ascii()
            && let Some(table) = ascii_sort_table()
            && table.write_into(s.as_bytes(), false, out)
        {
            return;
        }
        if win_sort_key_into(s, 0, out) {
            return;
        }
    }
    out.extend_from_slice(s.as_bytes());
}

/// 生成排序键；相同前缀的字符串，键的字节序与系统排序一致
pub fn sort_key(s: &str) -> Vec<u8> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(s.len().saturating_mul(3) + 8);
    write_sort_key_into(s, &mut out);
    out
}

// Span indices are bounded by worksheet dimensions. Byte offsets instead
// address a concatenation of variable-width keys, including parallel chunks.
#[inline]
pub(crate) fn rebase_sort_span(base: usize, (off, len): (usize, usize)) -> (usize, usize) {
    (base + off, len)
}

/// Batch-compute `zh-CN` sort keys for all spans in `text_arena` into one contiguous flat byte arena.
/// Uses the pure-ASCII fast path when possible and parallelizes large batches on `data_pool`.
pub(crate) fn build_sort_key_arena_from_spans(
    text_arena: &[u8],
    spans: &[(usize, usize)],
) -> (Vec<u8>, Vec<(usize, usize)>) {
    let n = spans.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }
    let all_ascii = text_arena.is_ascii();
    let min_par = if all_ascii { 8_192 } else { 256 };
    let workers = data_pool::max_workers().min(n / (min_par / 2).max(1));
    if workers >= 2 && n >= min_par {
        let n_chunks = (workers * 2).min(n.div_ceil(256));
        let chunk_len = n.div_ceil(n_chunks);
        let mut chunk_arenas: Vec<Vec<u8>> = vec![Vec::new(); n_chunks];
        let mut chunk_spans: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_chunks];
        let ca_ptr = chunk_arenas.as_mut_ptr() as usize;
        let cs_ptr = chunk_spans.as_mut_ptr() as usize;
        let next = AtomicUsize::new(0);
        // Warm `OnceLock` once before workers fan out.
        #[cfg(windows)]
        let _ = ascii_sort_table();
        data_pool::run_parallel(workers, |_| {
            loop {
                let ci = next.fetch_add(1, Ordering::Relaxed);
                if ci >= n_chunks {
                    break;
                }
                let start = ci * chunk_len;
                if start >= n {
                    continue;
                }
                let end = (start + chunk_len).min(n);
                let mut local_arena = Vec::with_capacity((end - start).saturating_mul(28));
                let mut local_spans = Vec::with_capacity(end - start);
                for &(off, blen) in &spans[start..end] {
                    let s = std::str::from_utf8(
                        &text_arena[off..off + blen],
                    )
                    .unwrap_or("");
                    let k_off = local_arena.len();
                    write_sort_key_into(s, &mut local_arena);
                    let k_len = local_arena.len() - k_off;
                    local_spans.push((k_off, k_len));
                }
                // Safety: each chunk index `ci` is claimed by at most one worker.
                unsafe {
                    *(ca_ptr as *mut Vec<u8>).add(ci) = local_arena;
                    *(cs_ptr as *mut Vec<(usize, usize)>).add(ci) = local_spans;
                }
            }
        });
        let total_bytes: usize = chunk_arenas.iter().map(Vec::len).sum();
        let mut arena = Vec::with_capacity(total_bytes);
        let mut out_spans = Vec::with_capacity(n);
        for (ca, cs) in chunk_arenas.into_iter().zip(chunk_spans) {
            let base = arena.len();
            arena.extend_from_slice(&ca);
            for (o, l) in cs {
                out_spans.push(rebase_sort_span(base, (o, l)));
            }
        }
        (arena, out_spans)
    } else {
        let mut arena = Vec::with_capacity(text_arena.len().saturating_mul(2) + n * 8);
        let mut out_spans = Vec::with_capacity(n);
        for &(off, blen) in spans {
            let s = std::str::from_utf8(&text_arena[off..off + blen])
                .unwrap_or("");
            let k_off = arena.len();
            write_sort_key_into(s, &mut arena);
            let k_len = arena.len() - k_off;
            out_spans.push((k_off, k_len));
        }
        (arena, out_spans)
    }
}

/// Batch-compute `zh-CN` sort keys for a slice of `&str` into one contiguous flat byte arena.
pub(crate) fn build_sort_key_arena_from_strs(strs: &[&str]) -> (Vec<u8>, Vec<(usize, usize)>) {
    let n = strs.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }
    let all_ascii = strs.iter().all(|s| s.is_ascii());
    let min_par = if all_ascii { 8_192 } else { 256 };
    let workers = data_pool::max_workers().min(n / (min_par / 2).max(1));
    if workers >= 2 && n >= min_par {
        let n_chunks = (workers * 2).min(n.div_ceil(256));
        let chunk_len = n.div_ceil(n_chunks);
        let mut chunk_arenas: Vec<Vec<u8>> = vec![Vec::new(); n_chunks];
        let mut chunk_spans: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_chunks];
        let ca_ptr = chunk_arenas.as_mut_ptr() as usize;
        let cs_ptr = chunk_spans.as_mut_ptr() as usize;
        let next = AtomicUsize::new(0);
        #[cfg(windows)]
        let _ = ascii_sort_table();
        data_pool::run_parallel(workers, |_| {
            loop {
                let ci = next.fetch_add(1, Ordering::Relaxed);
                if ci >= n_chunks {
                    break;
                }
                let start = ci * chunk_len;
                if start >= n {
                    continue;
                }
                let end = (start + chunk_len).min(n);
                let mut local_arena = Vec::with_capacity((end - start).saturating_mul(28));
                let mut local_spans = Vec::with_capacity(end - start);
                for &s in &strs[start..end] {
                    let k_off = local_arena.len();
                    write_sort_key_into(s, &mut local_arena);
                    let k_len = local_arena.len() - k_off;
                    local_spans.push((k_off, k_len));
                }
                // Safety: each chunk index `ci` is claimed by at most one worker.
                unsafe {
                    *(ca_ptr as *mut Vec<u8>).add(ci) = local_arena;
                    *(cs_ptr as *mut Vec<(usize, usize)>).add(ci) = local_spans;
                }
            }
        });
        let total_bytes: usize = chunk_arenas.iter().map(Vec::len).sum();
        let mut arena = Vec::with_capacity(total_bytes);
        let mut out_spans = Vec::with_capacity(n);
        for (ca, cs) in chunk_arenas.into_iter().zip(chunk_spans) {
            let base = arena.len();
            arena.extend_from_slice(&ca);
            for (o, l) in cs {
                out_spans.push(rebase_sort_span(base, (o, l)));
            }
        }
        (arena, out_spans)
    } else {
        let mut arena = Vec::with_capacity(n.saturating_mul(28));
        let mut out_spans = Vec::with_capacity(n);
        for &s in strs {
            let k_off = arena.len();
            write_sort_key_into(s, &mut arena);
            let k_len = arena.len() - k_off;
            out_spans.push((k_off, k_len));
        }
        (arena, out_spans)
    }
}

#[cfg(windows)]
fn win_sort_key_into(s: &str, flags: u32, out: &mut Vec<u8>) -> bool {
    use windows_sys::Win32::Globalization::{LCMapStringEx, LCMAP_SORTKEY};
    const ZH_CN_LOCALE: [u16; 6] = [
        b'z' as u16,
        b'h' as u16,
        b'-' as u16,
        b'C' as u16,
        b'N' as u16,
        0,
    ];

    let mut stack_wide = [0u16; 64];
    let heap_wide: Vec<u16>;
    let wide: &[u16] = if s.len() <= 64 {
        let mut len = 0usize;
        for u in s.encode_utf16() {
            stack_wide[len] = u;
            len += 1;
        }
        &stack_wide[..len]
    } else {
        heap_wide = s.encode_utf16().collect();
        &heap_wide
    };
    if wide.is_empty() {
        return true;
    }

    unsafe {
        // Fast single-syscall path using a 256-byte stack buffer (handles virtually all cell strings).
        let mut stack_out = [0u8; 256];
        let got = LCMapStringEx(
            ZH_CN_LOCALE.as_ptr(),
            LCMAP_SORTKEY | flags,
            wide.as_ptr(),
            wide.len() as i32,
            stack_out.as_mut_ptr() as *mut u16,
            stack_out.len() as i32,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if got > 0 && (got as usize) <= stack_out.len() {
            out.extend_from_slice(&stack_out[..got as usize]);
            return true;
        }

        // Fallback for very long strings exceeding the 256-byte stack buffer.
        let need = LCMapStringEx(
            ZH_CN_LOCALE.as_ptr(),
            LCMAP_SORTKEY | flags,
            wide.as_ptr(),
            wide.len() as i32,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if need <= 0 {
            return false;
        }
        let old_len = out.len();
        out.resize(old_len + need as usize, 0);
        let got2 = LCMapStringEx(
            ZH_CN_LOCALE.as_ptr(),
            LCMAP_SORTKEY | flags,
            wide.as_ptr(),
            wide.len() as i32,
            out[old_len..].as_mut_ptr() as *mut u16,
            need,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if got2 <= 0 {
            out.truncate(old_len);
            return false;
        }
        out.truncate(old_len + got2 as usize);
        true
    }
}

/// Formula comparison uses case-insensitive collation. Modern exact lookup additionally
/// ignores character width, whereas worksheet comparisons and criteria preserve width.
pub(crate) fn formula_text_key(s: &str, ignore_width: bool) -> Vec<u8> {
    if s.is_empty() {
        return Vec::new();
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{NORM_IGNORECASE, NORM_IGNOREWIDTH};
        if s.is_ascii()
            && let Some(table) = ascii_sort_table()
        {
            let mut out = Vec::with_capacity(s.len().saturating_mul(2) + 8);
            if table.write_into(s.as_bytes(), true, &mut out) {
                return out;
            }
        }
        let flags = NORM_IGNORECASE | if ignore_width { NORM_IGNOREWIDTH } else { 0 };
        let mut out = Vec::with_capacity(s.len().saturating_mul(2) + 8);
        if win_sort_key_into(s, flags, &mut out) {
            return out;
        }
    }
    s.chars().map(|c| {
        if ignore_width {
            match c {
                '　' => ' ',
                '！'..='～' => char::from_u32(c as u32 - 0xfee0).unwrap(),
                _ => c,
            }
        } else { c }
    }).flat_map(char::to_lowercase).collect::<String>().into_bytes()
}

/// 中文按拼音序比较
pub fn cmp_pinyin(a: &str, b: &str) -> std::cmp::Ordering {
    if a == b {
        return std::cmp::Ordering::Equal;
    }
    sort_key(a).cmp(&sort_key(b))
}

/// Excel「笔画排序」的表：`assets/stroke_order.bin` 是按 Excel 的
/// `SortMethod=xlStroke` 排出来的 27 584 个汉字（BMP，CJK 基本区 + 扩展 A）的顺序，
/// 每字 2 字节小端码位；数组下标即 Excel 笔画序里的次序。
static STROKE_ORDER: &[u8] = include_bytes!("../../../assets/stroke_order.bin");

fn stroke_index() -> &'static Vec<(u16, u16)> {
    static IDX: std::sync::OnceLock<Vec<(u16, u16)>> = std::sync::OnceLock::new();
    IDX.get_or_init(|| {
        let mut v: Vec<(u16, u16)> = STROKE_ORDER
            .chunks_exact(2)
            .enumerate()
            .map(|(i, c)| (u16::from_le_bytes([c[0], c[1]]), i as u16))
            .collect();
        v.sort_unstable();
        v
    })
}

/// 单字在 Excel 笔画序里的名次；表外字符（非 BMP 汉字、假名、字母等）返回 None
pub fn stroke_rank(ch: char) -> Option<u16> {
    let c = ch as u32;
    if c > 0xFFFF {
        return None;
    }
    let key = c as u16;
    stroke_index()
        .binary_search_by_key(&key, |e| e.0)
        .ok()
        .map(|i| stroke_index()[i].1)
}

/// Compare each string on one fixed key. Pinyin fallback based on the other
/// operand can make three mixed strings compare in a cycle.
pub(crate) fn stroke_key(ch: char) -> u32 {
    stroke_rank(ch).map_or(ch as u32, |rank| 0x110000 + u32::from(rank))
}

/// 中文按笔画序比较，表外字符先按码点排序。
pub fn cmp_stroke(a: &str, b: &str) -> std::cmp::Ordering {
    a.chars().map(stroke_key).cmp(b.chars().map(stroke_key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stroke_rank_follows_excel_xlstroke_sample() {
        // Excel 对 28 个字做 xlStroke 排序得到的顺序（scripts 里可复现）
        let sample = "一乙二十人三大小山川王天木中水火石目田白耳虫竹自行衣羊米";
        let ranks: Vec<u16> = sample.chars().filter_map(super::stroke_rank).collect();
        assert_eq!(ranks.len(), sample.chars().count(), "样字都应在表内");
        assert!(ranks.windows(2).all(|w| w[0] < w[1]), "名次应严格递增：{ranks:?}");
        assert_eq!(super::stroke_rank('一'), Some(0), "一是 Excel 笔画序第一");
    }

    #[test]
    fn cmp_stroke_matches_excel_ties() {
        use std::cmp::Ordering::Less;
        // 同画数时 Excel 的次序：三(3) 大(3) 小(3) 山(3) 川(3)
        for w in ["三", "大", "小", "山", "川"].windows(2) {
            assert_eq!(super::cmp_stroke(w[0], w[1]), Less, "{} 应排在 {} 前", w[0], w[1]);
        }
        // 四画：王 天 木 中 水 火
        for w in ["王", "天", "木", "中", "水", "火"].windows(2) {
            assert_eq!(super::cmp_stroke(w[0], w[1]), Less, "{} 应排在 {} 前", w[0], w[1]);
        }
        assert_eq!(super::cmp_stroke("张", "张"), std::cmp::Ordering::Equal);
    }

    #[test]
    fn pinyin_order_differs_from_codepoint() {
        // 张(zhang) 应排在 李(li) 之后；码位序里 张 U+5F20 < 李 U+674E
        assert_eq!(cmp_pinyin("李", "张"), std::cmp::Ordering::Less);
        assert_eq!(cmp_pinyin("王", "赵"), std::cmp::Ordering::Less);
    }

    #[test]
    fn ascii_prefix_stays_before_chinese() {
        assert_eq!(cmp_pinyin("A", "张"), std::cmp::Ordering::Less);
    }
}
