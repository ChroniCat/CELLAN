//! Pure-Rust normalized FastCDC (Gear rolling hash) content-defined chunking.
//!
//! Parameters: 16 KiB min, 64 KiB average, 256 KiB max.

use std::io::Read;

pub const MIN_CHUNK_SIZE: usize = 16 * 1024;
pub const AVG_CHUNK_SIZE: usize = 64 * 1024;
pub const MAX_CHUNK_SIZE: usize = 256 * 1024;

// Normalized FastCDC masks for AVG = 64 KiB (2^16):
// - MASK_S (17 bits set -> 1/128 KiB cut prob) suppresses small cuts in [MIN, AVG).
// - MASK_L (15 bits set -> 1/32 KiB cut prob) accelerates cuts in [AVG, MAX).
const MASK_S: u64 = 0x0000_d90f_3533_0000;
const MASK_L: u64 = 0x0000_d907_3531_0000;

const _: () = {
    assert!(MASK_S.count_ones() == 17);
    assert!(MASK_L.count_ones() == 15);
    assert!(MIN_CHUNK_SIZE < AVG_CHUNK_SIZE);
    assert!(AVG_CHUNK_SIZE < MAX_CHUNK_SIZE);
};

/// Deterministic 256-entry 64-bit Gear table generated via SplitMix64.
const fn build_gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut state: u64 = 0x4345_4c4c_414e_5631; // "CELLANV1"
    let mut i = 0;
    while i < 256 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[i] = z ^ (z >> 31);
        i += 1;
    }
    table
}

const GEAR: [u64; 256] = build_gear_table();

/// Compute the next content-defined chunk length inside `data`.
/// Returns `0` only if `data` is empty.
#[inline]
pub fn next_chunk_len(data: &[u8]) -> usize {
    let len = data.len();
    if len <= MIN_CHUNK_SIZE {
        return len;
    }
    let max_pos = len.min(MAX_CHUNK_SIZE);
    let mid_pos = len.min(AVG_CHUNK_SIZE);

    let mut fp: u64 = 0;
    let mut i = MIN_CHUNK_SIZE;

    while i < mid_pos {
        fp = (fp << 1).wrapping_add(GEAR[data[i] as usize]);
        if (fp & MASK_S) == 0 {
            return i + 1;
        }
        i += 1;
    }

    while i < max_pos {
        fp = (fp << 1).wrapping_add(GEAR[data[i] as usize]);
        if (fp & MASK_L) == 0 {
            return i + 1;
        }
        i += 1;
    }

    max_pos
}

/// Stream a `Read` source through normalized FastCDC in bounded memory (<= 512 KiB),
/// invoking `on_chunk` for each non-empty chunk.
pub fn chunk_stream<R, E>(
    mut reader: R,
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<u64, E>
where
    R: Read,
    E: From<std::io::Error>,
{
    const BUF_CAP: usize = MAX_CHUNK_SIZE * 2;
    let mut buf = vec![0u8; BUF_CAP];
    let mut filled = 0usize;
    let mut total = 0u64;
    let mut eof = false;

    loop {
        while !eof && filled < MAX_CHUNK_SIZE {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(E::from(e)),
            }
        }

        if filled == 0 {
            break;
        }

        let cut = if eof && filled <= MIN_CHUNK_SIZE {
            filled
        } else {
            next_chunk_len(&buf[..filled])
        };

        on_chunk(&buf[..cut])?;
        total += cut as u64;

        if cut < filled {
            buf.copy_within(cut..filled, 0);
            filled -= cut;
        } else {
            filled = 0;
        }
    }

    Ok(total)
}
