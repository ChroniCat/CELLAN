#![forbid(unsafe_code)]

//! Pure-Rust safe LZ4 block compression with 4-byte little-endian uncompressed length header.
//!
//! Wire format:
//! `[uncompressed_len: u32 LE][standard LZ4 block bytes]`
//!
//! Design goals:
//! - Zero `unsafe`, zero external crate / C-toolchain dependencies.
//! - Strict pre-allocation validation: rejects `uncompressed_len > max_decompressed_bytes`,
//!   impossible expansion ratios (`uncompressed_len > 255 * block.len()`), truncated inputs,
//!   zero or out-of-bounds match offsets, and trailing garbage before/during decoding.
//! - Fast 16 KiB stack hash table with LZ4 acceleration ramp on misses, plus an early-abort
//!   compressibility probe for inputs `>= 32 KiB` so embedded PNG/JPEG/high-entropy payloads
//!   bail out quickly and are sent uncompressed.

const HASH_LOG: usize = 12;
const HASH_SIZE: usize = 1 << HASH_LOG;
const HASH_MUL: u32 = 2_654_435_761;
const MIN_MATCH: usize = 4;
const MAX_DISTANCE: usize = 65_535;
const MFLIMIT: usize = 12;
const LAST_LITERALS: usize = 5;
const SKIP_TRIGGER_SHIFT: usize = 6;
/// Inputs at or above this size run an early-abort compressibility check.
pub const EARLY_ABORT_MIN_BYTES: usize = 32 * 1024;
const EARLY_ABORT_CHECKPOINT: usize = 16 * 1024;
const EARLY_ABORT_MID_WINDOW: usize = 4 * 1024;

#[inline(always)]
fn read_u32_le(src: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]])
}

#[inline(always)]
fn hash4(v: u32) -> usize {
    (v.wrapping_mul(HASH_MUL) >> (32 - HASH_LOG)) as usize
}

#[inline(always)]
fn write_length_ext(out: &mut Vec<u8>, mut extra: usize) {
    while extra >= 255 {
        out.push(255);
        extra -= 255;
    }
    out.push(extra as u8);
}

#[inline(always)]
fn emit_literals_only(out: &mut Vec<u8>, lits: &[u8]) {
    let lit_len = lits.len();
    if lit_len >= 15 {
        out.push(0xF0);
        write_length_ext(out, lit_len - 15);
    } else {
        out.push((lit_len as u8) << 4);
    }
    #[cfg(test)]
    crate::capacity::expansion_cost::add("lz4.literals", lits.len());
    out.extend_from_slice(lits);
}

/// Fast 4 KiB hash-match probe to confirm whether a secondary slice of a large input is
/// also high-entropy before bailing out early.
fn window_looks_compressible(window: &[u8]) -> bool {
    if window.len() < 64 {
        return false;
    }
    let mut table = [0u16; 512];
    let mut hits = 0usize;
    let mut probes = 0usize;
    let mut i = 0usize;
    let limit = window.len() - 4;
    while i <= limit {
        let v = read_u32_le(window, i);
        let h = ((v.wrapping_mul(HASH_MUL)) >> 23) as usize;
        let prev = table[h] as usize;
        table[h] = i as u16;
        if i > 0 && prev < i && read_u32_le(window, prev) == v {
            hits += 1;
        }
        probes += 1;
        i += 4;
    }
    // >= 4% 4-byte repeat hits indicates structured/compressible data.
    hits * 25 >= probes
}

#[inline]
fn extend_match(input: &[u8], mut a: usize, mut b: usize, limit: usize) -> usize {
    let start_b = b;
    while b + 8 <= limit {
        let wa = u64::from_le_bytes([
            input[a],
            input[a + 1],
            input[a + 2],
            input[a + 3],
            input[a + 4],
            input[a + 5],
            input[a + 6],
            input[a + 7],
        ]);
        let wb = u64::from_le_bytes([
            input[b],
            input[b + 1],
            input[b + 2],
            input[b + 3],
            input[b + 4],
            input[b + 5],
            input[b + 6],
            input[b + 7],
        ]);
        let diff = wa ^ wb;
        if diff != 0 {
            return (b - start_b) + (diff.trailing_zeros() as usize / 8);
        }
        a += 8;
        b += 8;
    }
    while b < limit && input[a] == input[b] {
        a += 1;
        b += 1;
    }
    b - start_b
}

// Extended literal/match lengths terminate with an extra byte, even for
// an exact multiple of 255. All lengths are at most u32::MAX on this target.
#[inline]
fn length_bytes(n: usize) -> usize {
    if n < 15 { 0 } else { 1 + (n - 15) / 255 }
}

/// Core LZ4 block compressor appending `[u32 LE uncompressed_len][LZ4 block]` to `out`.
///
/// When `early_abort_if_not_smaller` is `true`, bails out early on incompressible inputs
/// `>= EARLY_ABORT_MIN_BYTES` and also returns `false` if the final framed length is not
/// strictly smaller than `input.len()`, truncating `out` back to its original length.
fn compress_framed_core(input: &[u8], out: &mut Vec<u8>, early_abort_if_not_smaller: bool) -> bool {
    let Ok(uncompressed_u32) = u32::try_from(input.len()) else {
        return false;
    };
    let start = out.len();
    if early_abort_if_not_smaller && input.len() <= MFLIMIT {
        return false;
    }

    out.extend_from_slice(&uncompressed_u32.to_le_bytes());

    if input.is_empty() {
        return !early_abort_if_not_smaller;
    }

    if input.len() <= MFLIMIT {
        emit_literals_only(out, input);
        return true;
    }

    let mflimit = input.len() - MFLIMIT;
    let match_limit = input.len() - LAST_LITERALS;
    let mut table = [0u32; HASH_SIZE];
    table[hash4(read_u32_le(input, 0))] = 0;

    let mut anchor = 0usize;
    let mut ip = 1usize;
    let check_early_abort = early_abort_if_not_smaller && input.len() >= EARLY_ABORT_MIN_BYTES;
    let mut early_checked = false;

    'outer: while ip <= mflimit {
        // Find a match with LZ4's miss-acceleration stride.
        let mut forward_ip = ip;
        let mut search_match_nb = 1usize << SKIP_TRIGGER_SHIFT;
        let mut candidate: usize;
        loop {
            let cur_ip = forward_ip;
            #[cfg(test)]
            crate::capacity::expansion_cost::peak("lz4.search", cur_ip);
            if check_early_abort && !early_checked && cur_ip >= EARLY_ABORT_CHECKPOINT {
                early_checked = true;
                let produced = (out.len() - start - 4) + (cur_ip - anchor);
                // Less than ~1.56% reduction over the first 16 KiB. Probe both
                // the middle and the tail in case a large picture precedes sheet data.
                if produced >= cur_ip - (cur_ip >> 6) {
                    let mid = input.len() / 2;
                    let tail = input.len() - EARLY_ABORT_MID_WINDOW;
                    if !window_looks_compressible(&input[mid..mid + EARLY_ABORT_MID_WINDOW])
                        && !window_looks_compressible(&input[tail..])
                    {
                        out.truncate(start);
                        return false;
                    }
                }
            }
            let step = search_match_nb >> SKIP_TRIGGER_SHIFT;
            search_match_nb = search_match_nb.saturating_add(1);
            forward_ip = cur_ip + step;
            if forward_ip > mflimit {
                break 'outer;
            }
            let seq = read_u32_le(input, cur_ip);
            let h = hash4(seq);
            let ref_pos = table[h] as usize;
            table[h] = cur_ip as u32;
            if ref_pos < cur_ip
                && cur_ip - ref_pos <= MAX_DISTANCE
                && read_u32_le(input, ref_pos) == seq
            {
                ip = cur_ip;
                candidate = ref_pos;
                break;
            }
        }

        // Extend match backwards while staying inside current literal run.
        while ip > anchor && candidate > 0 && input[ip - 1] == input[candidate - 1] {
            ip -= 1;
            candidate -= 1;
        }

        let offset = (ip - candidate) as u16;
        let lit_len = ip - anchor;
        let extra_match = extend_match(input, candidate + MIN_MATCH, ip + MIN_MATCH, match_limit);
        let match_len = MIN_MATCH + extra_match;
        let ml_code = extra_match; // match_len - 4

        if early_abort_if_not_smaller {
            // token + literals + offset + match extension, then at least the last token and tail.
            let bytes = 1 + length_bytes(lit_len) + lit_len + 2 + length_bytes(ml_code)
                + 1 + LAST_LITERALS;
            if crate::capacity::checked_total(out.len() - start, 1, bytes, input.len() - 1).is_none() {
                out.truncate(start);
                return false;
            }
        }

        let tok_lit = lit_len.min(15) as u8;
        let tok_ml = ml_code.min(15) as u8;
        out.push((tok_lit << 4) | tok_ml);

        if lit_len >= 15 {
            write_length_ext(out, lit_len - 15);
        }
        #[cfg(test)]
        crate::capacity::expansion_cost::add("lz4.literals", lit_len);
        out.extend_from_slice(&input[anchor..ip]);
        out.extend_from_slice(&offset.to_le_bytes());
        if ml_code >= 15 {
            write_length_ext(out, ml_code - 15);
        }

        ip += match_len;
        anchor = ip;

        if ip <= mflimit {
            let prev = ip - 2;
            table[hash4(read_u32_le(input, prev))] = prev as u32;
        }
    }

    // Emit final literals-only sequence (always >= LAST_LITERALS bytes here).
    let tail = input.len() - anchor;
    if early_abort_if_not_smaller
        && crate::capacity::checked_total(
            out.len() - start, 1, 1 + length_bytes(tail) + tail, input.len() - 1,
        ).is_none()
    {
        out.truncate(start);
        return false;
    }
    emit_literals_only(out, &input[anchor..]);
    true
}

/// Compress `input` into `[u32 LE uncompressed_len][LZ4 block]` unconditionally.
pub fn compress_framed(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + input.len().min(65_536));
    compress_framed_into(input, &mut out);
    out
}

/// Append `[u32 LE uncompressed_len][LZ4 block]` to `out` unconditionally.
pub fn compress_framed_into(input: &[u8], out: &mut Vec<u8>) {
    let ok = compress_framed_core(input, out, false);
    debug_assert!(ok, "input length exceeds u32::MAX");
}

/// Try to compress `input` into `[u32 LE uncompressed_len][LZ4 block]`, returning `None`
/// if the input triggers early-abort high-entropy detection (`>= 32 KiB`) or does not shrink.
pub fn try_compress_framed(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len().min(EARLY_ABORT_MID_WINDOW));
    if try_compress_framed_into(input, &mut out) {
        Some(out)
    } else {
        None
    }
}

/// Try to append `[u32 LE uncompressed_len][LZ4 block]` directly into `out`.
///
/// Returns `true` if the appended bytes are strictly shorter than `input.len()`.
/// Otherwise truncates `out` back to its prior length and returns `false`.
pub fn try_compress_framed_into(input: &[u8], out: &mut Vec<u8>) -> bool {
    compress_framed_core(input, out, true)
}

/// Decompress a length-prefixed LZ4 block `[u32 LE uncompressed_len][LZ4 block]`.
///
/// Strictly validates the declared length against both `max_decompressed_bytes` and the
/// theoretical LZ4 block expansion ceiling (`255 * block.len()`) BEFORE allocating output
/// memory, and rejects truncated, zero-offset, out-of-bounds, or corrupt sequences.
pub fn decompress_framed(input: &[u8], max_decompressed_bytes: usize) -> Option<Vec<u8>> {
    if input.len() < 4 {
        return None;
    }
    let expected_len = u32::from_le_bytes([input[0], input[1], input[2], input[3]]) as usize;
    if expected_len > max_decompressed_bytes {
        return None;
    }
    let block = &input[4..];
    if expected_len == 0 {
        return block.is_empty().then(Vec::new);
    }
    if block.is_empty() {
        return None;
    }
    // Every valid LZ4 block of B >= 1 bytes expands to strictly at most 255 * B bytes.
    // Checking this before allocation rejects forged OOM length headers on tiny payloads.
    if (expected_len as u64) > (block.len() as u64).saturating_mul(255) {
        return None;
    }

    let mut out = Vec::with_capacity(expected_len);
    let mut ip = 0usize;

    loop {
        if ip >= block.len() {
            // Valid non-empty LZ4 blocks must end immediately after the final literal run,
            // never right after a match with no trailing literals sequence.
            return None;
        }
        let token = block[ip];
        ip += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= block.len() {
                    return None;
                }
                let ext = block[ip] as usize;
                ip += 1;
                lit_len = lit_len.checked_add(ext)?;
                if lit_len > expected_len - out.len() {
                    return None;
                }
                if ext != 255 {
                    break;
                }
            }
        }

        if lit_len > block.len() - ip || lit_len > expected_len - out.len() {
            return None;
        }
        out.extend_from_slice(&block[ip..ip + lit_len]);
        ip += lit_len;

        if ip == block.len() {
            // Final sequence has literals only: match nibble must be 0 and output length exact.
            if (token & 0x0F) != 0 || out.len() != expected_len {
                return None;
            }
            return Some(out);
        }

        if block.len() - ip < 2 {
            return None;
        }
        let offset = u16::from_le_bytes([block[ip], block[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > out.len() {
            return None;
        }

        let mut match_len = (token & 0x0F) as usize + MIN_MATCH;
        if (token & 0x0F) == 15 {
            loop {
                if ip >= block.len() {
                    return None;
                }
                let ext = block[ip] as usize;
                ip += 1;
                match_len = match_len.checked_add(ext)?;
                if match_len > expected_len - out.len() {
                    return None;
                }
                if ext != 255 {
                    break;
                }
            }
        }

        if match_len > expected_len - out.len() {
            return None;
        }

        let match_start = out.len() - offset;
        if offset == 1 {
            let b = out[match_start];
            out.resize(out.len() + match_len, b);
        } else if offset >= match_len {
            out.extend_from_within(match_start..match_start + match_len);
        } else {
            // Overlapping match copy in doubling chunks (exact periodic extension, O(log match_len) memcpys).
            let mut remaining = match_len;
            while remaining > 0 {
                let avail = out.len() - match_start;
                let step = remaining.min(avail);
                out.extend_from_within(match_start..match_start + step);
                remaining -= step;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random_bytes(len: usize, mut seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            out.push((seed >> 24) as u8);
        }
        out
    }

    #[test]
    fn wire_lz4_roundtrip_vectors_edge_lengths_and_incompressible() {
        // 1. Edge lengths 0..=32 plus powers of two and odd boundary sizes.
        let mut lengths: Vec<usize> = (0..=32).collect();
        lengths.extend([
            63, 64, 65, 127, 128, 255, 256, 257, 511, 512, 1024, 4096, 16_384, 32_768, 65_535,
            65_536, 65_540, 131_072,
        ]);
        for len in lengths {
            // Pattern with literals + short/long matches + overlapping RLE + distance boundaries.
            let mut data = Vec::with_capacity(len);
            for i in 0..len {
                let b = match i % 29 {
                    0..=7 => b'A',
                    8..=15 => b"01234567"[i % 8],
                    16..=20 => ((i / 29) & 0xFF) as u8,
                    _ => b"CELLAN_LZ4"[i % 10],
                };
                data.push(b);
            }
            let framed = compress_framed(&data);
            let dec = decompress_framed(&framed, 64 * 1024 * 1024)
                .unwrap_or_else(|| panic!("decompress failed for len={len}"));
            assert_eq!(dec, data, "roundtrip mismatch at len={len}");
        }

        // 2. Overlapping match patterns (offset = 1, 2, 3, 5, 7, 16) and very long matches (> 300 bytes).
        for period in [1usize, 2, 3, 5, 7, 16] {
            let pattern: Vec<u8> = (0..period).map(|i| b'a' + (i as u8)).collect();
            let mut input = Vec::with_capacity(4096);
            while input.len() < 4096 {
                input.extend_from_slice(&pattern);
            }
            input.truncate(4096);
            let compressed = try_compress_framed(&input).expect("periodic data must shrink");
            assert!(
                compressed.len() < 128,
                "periodic period={period} should compress strongly, got {}B",
                compressed.len()
            );
            assert_eq!(
                decompress_framed(&compressed, 1024 * 1024).as_deref(),
                Some(input.as_slice()),
                "overlapping match roundtrip failed for period={period}"
            );
        }

        // 3. Long literal run (> 270 bytes of unique bytes followed by match).
        let mut long_lit = pseudo_random_bytes(600, 0x1234_5678_9ABC_DEF0);
        long_lit.extend_from_slice(&[0x55; 512]);
        let framed_lit = try_compress_framed(&long_lit).expect("long literal + run must shrink");
        assert_eq!(
            decompress_framed(&framed_lit, 1024 * 1024).as_deref(),
            Some(long_lit.as_slice())
        );

        // 4. Spreadsheet-like repetitive JSON compresses dramatically.
        let mut json = String::from("{\"t\":\"Ops\",\"ops\":[");
        for i in 0..512 {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"sheet\":0,\"row\":{i},\"col\":2,\"value\":{{\"Number\":12345.67}},\"formula\":null,\"ts\":{},\"site\":1}}",
                100 + i
            ));
        }
        json.push_str("]}");
        let lz4_json = try_compress_framed(json.as_bytes()).expect("JSON must compress");
        assert!(
            lz4_json.len() * 4 < json.len(),
            "repetitive JSON should achieve >4x LZ4 ratio: {} vs {}",
            lz4_json.len(),
            json.len()
        );
        assert_eq!(
            decompress_framed(&lz4_json, 64 * 1024 * 1024).as_deref(),
            Some(json.as_bytes())
        );

        // 5. High-entropy / incompressible inputs (>= 32 KiB and 128 KiB) trigger early-abort
        //    and return None (both try_compress_framed and try_compress_framed_into restore `out`).
        for &sz in &[32 * 1024usize, 64 * 1024, 128 * 1024] {
            let noisy = pseudo_random_bytes(sz, 0xCAFE_BABE_DEAD_BEEF ^ (sz as u64));
            assert!(
                try_compress_framed(&noisy).is_none(),
                "high-entropy {sz}B payload must bail out and return None"
            );
            let mut prefix_buf = vec![0xDE, 0xAD, 0xBE, 0xEF];
            assert!(!try_compress_framed_into(&noisy, &mut prefix_buf));
            assert_eq!(prefix_buf, vec![0xDE, 0xAD, 0xBE, 0xEF]);
            // Unconditional compress_framed still roundtrips incompressible payloads accurately.
            let raw_framed = compress_framed(&noisy);
            assert_eq!(
                decompress_framed(&raw_framed, 64 * 1024 * 1024).as_deref(),
                Some(noisy.as_slice())
            );
        }

        // 6. Mixed payload: 20 KiB incompressible PNG-like header + 64 KiB repetitive sheet data
        //    must NOT falsely bail out thanks to midpoint compressibility probe!
        let mut mixed = pseudo_random_bytes(20 * 1024, 0xFEED_FACE_1234_5678);
        for i in 0..2048u32 {
            mixed.extend_from_slice(&i.to_le_bytes());
            mixed.extend_from_slice(b"{\"sheet\":0,\"val\":1000.00}\n");
        }
        let mixed_lz4 = try_compress_framed(&mixed)
            .expect("mixed incompressible header + repetitive body must still compress");
        assert!(mixed_lz4.len() < mixed.len());
        assert_eq!(
            decompress_framed(&mixed_lz4, 64 * 1024 * 1024).as_deref(),
            Some(mixed.as_slice())
        );

        // 7. Hand-crafted standard LZ4 block vector: "abcdabcdabcd" (12 bytes)
        //    4 literals "abcd", offset=4, match_len=8 (token=(4<<4)|(8-4)=0x44), then wait:
        //    standard block ending with 5 literals: "abcd" + match(off=4,len=4) + 5 lits "bcdef" = "abcdabcdbcdef" (13B)
        let mut std_vec = Vec::new();
        std_vec.extend_from_slice(&13u32.to_le_bytes());
        std_vec.push(0x40); // 4 literals, match_len = 0 + 4 = 4
        std_vec.extend_from_slice(b"abcd");
        std_vec.extend_from_slice(&4u16.to_le_bytes());
        std_vec.push(0x50); // final 5 literals, match nibble = 0
        std_vec.extend_from_slice(b"bcdef");
        assert_eq!(
            decompress_framed(&std_vec, 1024).as_deref(),
            Some(b"abcdabcdbcdef".as_slice())
        );
    }

    #[test]
    fn wire_lz4_rejects_truncated_corrupt_and_oom_length_header() {
        // 1. Too short for 4-byte header.
        for len in 0..4 {
            assert!(decompress_framed(&vec![0u8; len], 1024).is_none());
        }

        // 2. OOM length header > max_decompressed_bytes (e.g. u32::MAX or max + 1) rejected pre-alloc.
        let mut oom_max = Vec::new();
        oom_max.extend_from_slice(&u32::MAX.to_le_bytes());
        oom_max.extend_from_slice(&[0x10, b'a']);
        assert!(decompress_framed(&oom_max, 64 * 1024 * 1024).is_none());

        let mut oom_plus_one = Vec::new();
        oom_plus_one.extend_from_slice(&(1025u32).to_le_bytes());
        oom_plus_one.extend_from_slice(&[0x10, b'a']);
        assert!(decompress_framed(&oom_plus_one, 1024).is_none());

        // 3. Impossible expansion ratio (tiny block claiming 64 MiB <= max) rejected pre-alloc!
        let mut fake_ratio = Vec::new();
        fake_ratio.extend_from_slice(&(64u32 * 1024 * 1024).to_le_bytes());
        fake_ratio.extend_from_slice(&[0x10, b'a', 0x01, 0x00]);
        assert!(decompress_framed(&fake_ratio, 64 * 1024 * 1024).is_none());

        // 4. Zero uncompressed_len with trailing garbage bytes rejected.
        assert!(decompress_framed(&[0, 0, 0, 0, 0x00], 1024).is_none());
        assert_eq!(decompress_framed(&[0, 0, 0, 0], 1024), Some(Vec::new()));

        // 5. Non-zero uncompressed_len with empty block rejected.
        assert!(decompress_framed(&[5, 0, 0, 0], 1024).is_none());

        // 6. Offset == 0 rejected.
        let zero_offset = [
            8u8, 0, 0, 0, // uncompressed_len = 8
            0x40, b'a', b'b', b'c', b'd', // 4 literals, match_len = 4
            0x00, 0x00, // INVALID offset = 0
            0x00,
        ];
        assert!(decompress_framed(&zero_offset, 1024).is_none());

        // 7. Out-of-bounds offset (> out.len()) rejected.
        let oob_offset = [
            8u8, 0, 0, 0, // uncompressed_len = 8
            0x40, b'a', b'b', b'c', b'd', // out.len() = 4
            0x05, 0x00, // INVALID offset = 5 > 4
            0x00,
        ];
        assert!(decompress_framed(&oob_offset, 1024).is_none());

        // 8. Truncated at every prefix of a valid compressed block rejected.
        let sample = b"HEADER_0001_HEADER_0001_HEADER_0001_HEADER_0001_TRAILER!".to_vec();
        let valid = compress_framed(&sample);
        assert_eq!(decompress_framed(&valid, 1024).as_deref(), Some(sample.as_slice()));
        for cut in 0..valid.len() {
            assert!(
                decompress_framed(&valid[..cut], 1024).is_none(),
                "truncated frame of len {cut}/{} must be rejected",
                valid.len()
            );
        }

        // 9. Trailing garbage byte appended to valid block rejected.
        let mut trailing = valid.clone();
        trailing.push(0x00);
        assert!(decompress_framed(&trailing, 1024).is_none());

        // 10. Declared uncompressed_len mismatch (too small or too large) rejected.
        let mut wrong_len_small = valid.clone();
        wrong_len_small[0..4].copy_from_slice(&((sample.len() - 1) as u32).to_le_bytes());
        assert!(decompress_framed(&wrong_len_small, 1024).is_none());

        let mut wrong_len_big = valid.clone();
        wrong_len_big[0..4].copy_from_slice(&((sample.len() + 1) as u32).to_le_bytes());
        assert!(decompress_framed(&wrong_len_big, 1024).is_none());

        // 11. Truncated literal-length extension (0xFF at EOF) rejected.
        let trunc_lit_ext = [30u8, 0, 0, 0, 0xF0, 0xFF];
        assert!(decompress_framed(&trunc_lit_ext, 1024).is_none());

        // 12. Truncated match-length extension (0xFF at EOF) rejected.
        let trunc_ml_ext = [40u8, 0, 0, 0, 0x1F, b'a', 0x01, 0x00, 0xFF];
        assert!(decompress_framed(&trunc_ml_ext, 1024).is_none());

        // 13. Last sequence with non-zero match nibble (chopped offset) rejected.
        let chopped_offset = [4u8, 0, 0, 0, 0x41, b'a', b'b', b'c', b'd'];
        assert!(decompress_framed(&chopped_offset, 1024).is_none());

        // 14. Block ending right after a match (missing final literals sequence) rejected.
        let ends_after_match = [
            8u8, 0, 0, 0,
            0x40, b'a', b'b', b'c', b'd',
            0x04, 0x00,
        ];
        assert!(decompress_framed(&ends_after_match, 1024).is_none());
    }
}

#[cfg(test)]
mod literal_cost_tests {
    use super::*;
    use crate::capacity::expansion_cost::observe;

    fn random_vector(len: usize) -> Vec<u8> {
        let mut state = 12345u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 21) as u8
            })
            .collect()
    }

    #[test]
    fn optional_compression_abandons_long_literal_search_and_preserves_output_prefix() {
        let prefix = b"batch-17";
        let mut missed = Vec::new();
        for len in [EARLY_ABORT_MIN_BYTES, 2 * EARLY_ABORT_MIN_BYTES, 1 << 20, 8 << 20] {
            let input = random_vector(len);
            let mut out = prefix.to_vec();
            let (smaller, cost) = observe(None, || try_compress_framed_into(&input, &mut out));
            let copied = cost.get("lz4.literals");
            let scanned = cost.get("lz4.search");
            eprintln!("input={len} search={scanned} copied={copied} cap={}", out.capacity());
            assert!(!smaller);
            assert_eq!(out.as_slice(), prefix);
            missed.push((len, scanned, copied, out.capacity()));

            let ((), forced) = observe(None, || compress_framed_into(&input, &mut out));
            assert_eq!(&out[..prefix.len()], prefix);
            assert_eq!(decompress_framed(&out[prefix.len()..], len).unwrap(), input);
            assert!(forced.get("lz4.literals") > len / 2, "正对照应记录实际复制");
            assert!(forced.get("lz4.search") > len / 2);
            for run in [len / 3..len, 0..len / 2, len - len / 8..len] {
                let mut mixed = input.clone();
                mixed[run].fill(b'x');
                let mut out = prefix.to_vec();
                assert!(try_compress_framed_into(&mixed, &mut out));
                assert_eq!(&out[..prefix.len()], prefix);
                assert!(out.len() - prefix.len() < len);
                assert_eq!(decompress_framed(&out[prefix.len()..], len).unwrap(), mixed);
            }
        }
        // 输出前缀并不计入本次压缩长度。窗口探测和主游标分开计量。
        for (len, scanned, copied, capacity) in missed {
            assert!(scanned > 0 && scanned <= EARLY_ABORT_CHECKPOINT + 1024, "{len} {scanned}");
            assert!(copied < len / 2 && capacity < len, "{len} {copied} {capacity}");
        }
    }

    #[test]
    fn optional_equal_length_frame_and_literal_tail_do_not_copy_unprofitable_bytes() {
        // 14 个相同字节通常编码为 4 + (1 + 1 + 2) + (1 + 5) = 14 字节。
        let same = (13..=64)
            .map(|n| vec![b'A'; n])
            .find(|v| compress_framed(v).len() == v.len())
            .expect("需要恰好等长的对照帧");
        let mut out = b"prefix".to_vec();
        assert!(!try_compress_framed_into(&same, &mut out));
        assert_eq!(out, b"prefix");
        // 未达到探测门槛，只有最后一段的实际编码长度能够排除它。
        let short = random_vector(EARLY_ABORT_CHECKPOINT / 2);
        let (ok, cost) = observe(None, || try_compress_framed_into(&short, &mut out));
        assert!(!ok);
        assert_eq!(out, b"prefix");
        assert_eq!(cost.get("lz4.literals"), 0);
    }
}
