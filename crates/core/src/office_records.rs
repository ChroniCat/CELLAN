//! Record types in the [MS-XLS] and [MS-XLSB] By Number tables, §2.3.2.
//! Native applications can silently discard extension records on a format conversion.
//! https://learn.microsoft.com/openspecs/office_file_formats/ms-xls/43684742-8fcd-4fcd-92df-157d8d7241f9
//! https://learn.microsoft.com/openspecs/office_file_formats/ms-xlsb/30e2eaae-0b1e-4e8e-a465-e1ce5575868d
use anyhow::{Result, ensure};
use std::io::{self, Read};
#[rustfmt::skip]
pub(super) fn biff8(tag: u16) -> bool {
    matches!(tag,
        6 | 10 | 12..=21 | 23..=29 | 34..=35 | 38..=43 | 47 | 49 | 51 | 60..=61 | 64..=66 | 77 | 80..=82
        | 85 | 89..=97 | 99 | 125 | 128..=134 | 140..=141 | 144 | 146 | 151..=158 | 160..=161 |
        174..=178 | 180..=182 | 184..=185 | 189..=190 | 193 | 197..=211 | 213 | 215..=218 | 220..=222 |
        224..=227 | 229 | 233 | 235..=237 | 239..=242 | 244..=249 | 251..=253 | 255..=256 | 259 | 290 |
        311..=312 | 315 | 317..=320 | 330..=331 | 333..=340 | 351..=353 | 401..=408 | 425..=434 |
        437..=446 | 448..=450 | 512..=513 | 515..=517 | 519..=520 | 523 | 545 | 549 | 566 | 574 | 638 |
        659 | 1048 | 1054 | 1084 | 1212 | 2048..=2064 | 2066..=2067 | 2128..=2138 | 2146..=2152 |
        2154..=2156 | 2161..=2162 | 2164..=2175 | 2180..=2192 | 2194..=2207 | 2211..=2215 | 4097..=4099
        | 4102..=4103 | 4105..=4109 | 4116..=4130 | 4132..=4135 | 4146..=4149 | 4154 | 4156..=4161 |
        4163..=4166 | 4168 | 4170..=4171 | 4174..=4177 | 4187..=4189 | 4191..=4200
    )
}
#[rustfmt::skip]
fn biff12(tag: u16) -> bool {
    matches!(tag,
        0..=11 | 19..=40 | 42..=60 | 62 | 64..=70 | 128..=148 | 151..=355 | 357..=364 | 366..=401 |
        403..=527 | 530..=542 | 548..=562 | 564..=566 | 569..=570 | 572..=574 | 577..=620 | 625..=646 |
        648..=669 | 671..=681 | 1024..=1059 | 1061..=1073 | 1075..=1105 | 1111..=1126 | 1128..=1150 |
        1152..=1173 | 1177..=1178 | 1180..=1182 | 2048..=2058 | 2060 | 2067..=2073 | 2075..=2141 | 3073
        | 4096..=4097 | 5002..=5003 | 5081..=5090 | 5092..=5097 | 5099..=5103 | 5105 | 5108..=5114 |
        5117 | 5127 | 5130..=5146 | 5153
    )
}

const MAX_BIFF8_RECORD: usize = 8224;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WpsExtension {
    pub(super) xf_count: usize,
    pub(super) sheet_count: usize,
}

// WPS writes an extra BIFF-framed root stream alongside the Workbook stream:
// - 0x0809 (16 bytes): BOF
// - 0x0FFB (+ optional 0x003C CONTINUE chunks when > 8224 bytes):
//   u32 checksum + u16 xf_count + xf_count * 8-byte per-XF extended attributes
// - 0x0FF7 (12 bytes each, 0..sheet_count): per-sheet paper size metadata
// - 0x000A (0 bytes): EOF
// None of these validated records carry cell coordinates; unrecognized records
// or malformed lengths are still rejected.
pub(super) fn inspect_wps_extension(input: &mut impl Read) -> Result<WpsExtension> {
    let mut input = io::BufReader::new(input);
    let mut header = [0u8; 4];
    let mut stage = 0u8;
    let mut xf_count = 0usize;
    let mut ffb_expected = 0usize;
    let mut ffb_seen = 0usize;
    let mut sheet_count = 0usize;

    while input.read(&mut header[..1])? != 0 {
        input.read_exact(&mut header[1..])?;
        let tag = u16::from_le_bytes([header[0], header[1]]);
        let size = u16::from_le_bytes([header[2], header[3]]);
        let size_usize = usize::from(size);
        let bail_unrecognized = || {
            anyhow::anyhow!(
                "WPS 扩展流含未识别的记录 0x{tag:04X} 或长度 {size}，无法验证其中的位置引用"
            )
        };

        match (stage, tag) {
            (0, 0x0809) if size_usize == 16 => {
                ensure!(
                    io::copy(&mut input.by_ref().take(16), &mut io::sink())? == 16,
                    "WPS 扩展流不完整"
                );
                stage = 1;
            }
            (1, 0x0ffb) if (6..=MAX_BIFF8_RECORD).contains(&size_usize) => {
                let mut ffb_head = [0u8; 6];
                input.read_exact(&mut ffb_head).map_err(|_| anyhow::anyhow!("WPS 扩展流不完整"))?;
                xf_count = usize::from(u16::from_le_bytes([ffb_head[4], ffb_head[5]]));
                ffb_expected = 6usize
                    .checked_add(xf_count.checked_mul(8).ok_or_else(bail_unrecognized)?)
                    .ok_or_else(bail_unrecognized)?;
                if size_usize > ffb_expected {
                    return Err(bail_unrecognized());
                }
                let rem = (size_usize - 6) as u64;
                ensure!(
                    io::copy(&mut input.by_ref().take(rem), &mut io::sink())? == rem,
                    "WPS 扩展流不完整"
                );
                ffb_seen = size_usize;
                stage = 2;
            }
            (2, 0x003c)
                if size_usize > 0
                    && size_usize <= MAX_BIFF8_RECORD
                    && ffb_seen < ffb_expected
                    && ffb_seen.checked_add(size_usize).is_some_and(|n| n <= ffb_expected) =>
            {
                let take = u64::from(size);
                ensure!(
                    io::copy(&mut input.by_ref().take(take), &mut io::sink())? == take,
                    "WPS 扩展流不完整"
                );
                ffb_seen += size_usize;
            }
            (2 | 3, 0x0ff7) if size_usize == 12 && ffb_seen == ffb_expected => {
                let mut body = [0u8; 12];
                input.read_exact(&mut body).map_err(|_| anyhow::anyhow!("WPS 扩展流不完整"))?;
                let idx = usize::from(u16::from_le_bytes([body[0], body[1]]));
                if idx != sheet_count {
                    return Err(bail_unrecognized());
                }
                sheet_count += 1;
                stage = 3;
            }
            (2 | 3, 0x000a) if size_usize == 0 && ffb_seen == ffb_expected => {
                stage = 4;
            }
            _ => return Err(bail_unrecognized()),
        }
    }
    ensure!(stage == 4 && ffb_seen == ffb_expected, "WPS 扩展流不完整");
    Ok(WpsExtension {
        xf_count,
        sheet_count,
    })
}

pub(super) fn inspect_biff12(input: &mut impl Read, part: &str) -> Result<Vec<[u8; 16]>> {
    let mut uids = Vec::new();
    let mut previous = 0;
    let mut reader = io::BufReader::new(input);
    let mut byte = [0u8; 1];
    while reader.read(&mut byte)? == 1 {
        let mut id = u16::from(byte[0] & 127);
        if byte[0] & 128 != 0 {
            reader.read_exact(&mut byte)?;
            ensure!(byte[0] < 128, "无效的 BIFF12 记录编号");
            id += u16::from(byte[0]) << 7;
        }
        let mut len = 0u64;
        for shift in [0, 7, 14, 21] {
            reader.read_exact(&mut byte)?;
            len += u64::from(byte[0] & 127) << shift;
            if byte[0] < 128 {
                break;
            }
            ensure!(shift < 21, "BIFF12 记录长度无效");
        }
        // Excel 2021 writes a 16-byte object UID record on these streams. The
        // saved package carries the same UIDs (checked at reassembly). The
        // three legacy calculation-chain records encode a rebuildable cache.
        let uid = id == 0x0c00
            && len == 16
            && (matches!(part, "xl/workbook.bin" | "xl/styles.bin")
                || part.starts_with("xl/worksheets/")
                || part.starts_with("xl/comments"));
        ensure!(previous != 0x0c00 || id == 0x26, "未识别的对象标识记录边界");
        let chain =
            part == "xl/calcchain.bin" && matches!((id, len), (0x210 | 0x211, 0) | (0x3f, 13));
        ensure!(
            biff12(id) || uid || chain,
            "{part} 含未识别的 BIFF12 记录 0x{id:04X}，无法迁移其中的位置引用"
        );
        if uid {
            ensure!(previous == 0x25, "未识别的对象标识记录位置");
            let mut value = [0u8; 16];
            reader.read_exact(&mut value)?;
            uids.push(value);
            previous = id;
            continue;
        }
        previous = id;
        ensure!(
            io::copy(&mut reader.by_ref().take(len), &mut io::sink())? == len,
            "BIFF12 记录不完整"
        );
    }
    ensure!(previous != 0x0c00, "不完整的对象标识记录");
    Ok(uids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_rec(out: &mut Vec<u8>, tag: u16, body: &[u8]) {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&(body.len() as u16).to_le_bytes());
        out.extend_from_slice(body);
    }

    fn build_wps_ext(xf_count: u16, sheet_count: u16) -> Vec<u8> {
        let mut out = Vec::new();
        push_rec(&mut out, 0x0809, &[0; 16]);
        let mut payload = Vec::with_capacity(6 + usize::from(xf_count) * 8);
        payload.extend_from_slice(&0x5CBD_22B7u32.to_le_bytes());
        payload.extend_from_slice(&xf_count.to_le_bytes());
        payload.resize(6 + usize::from(xf_count) * 8, 0x11);
        for (idx, chunk) in payload.chunks(MAX_BIFF8_RECORD).enumerate() {
            push_rec(&mut out, if idx == 0 { 0x0ffb } else { 0x003c }, chunk);
        }
        for i in 0..sheet_count {
            let mut body = [0u8; 12];
            body[..2].copy_from_slice(&i.to_le_bytes());
            body[2..4].copy_from_slice(&9u16.to_le_bytes());
            push_rec(&mut out, 0x0ff7, &body);
        }
        push_rec(&mut out, 0x000a, &[]);
        out
    }

    #[test]
    fn wps_extension_accepts_variable_xf_counts_and_continue_chunks() {
        for (xfs, sheets) in [(64, 1), (65, 1), (597, 1), (1264, 2), (2564, 5)] {
            let bytes = build_wps_ext(xfs, sheets);
            let parsed = inspect_wps_extension(&mut bytes.as_slice())
                .unwrap_or_else(|e| panic!("xfs={xfs} sheets={sheets}: {e:#}"));
            assert_eq!(
                parsed,
                WpsExtension {
                    xf_count: usize::from(xfs),
                    sheet_count: usize::from(sheets),
                }
            );
        }
    }

    #[test]
    fn wps_extension_rejects_malformed_lengths_continue_and_unknown_records() {
        // 1. Declared xf_count (597) does not match payload bytes (4780 != 4782)
        let mut short_ffb = Vec::new();
        push_rec(&mut short_ffb, 0x0809, &[0; 16]);
        let mut body = vec![0u8; 4780];
        body[4..6].copy_from_slice(&597u16.to_le_bytes());
        push_rec(&mut short_ffb, 0x0ffb, &body);
        push_rec(&mut short_ffb, 0x000a, &[]);
        assert!(inspect_wps_extension(&mut short_ffb.as_slice()).is_err());

        // 2. CONTINUE after 0x0FF7 is rejected
        let mut bad_continue = build_wps_ext(64, 1);
        let eof_pos = bad_continue.len() - 4;
        bad_continue.splice(eof_pos..eof_pos, [0x3c, 0x00, 2, 0, 1, 2]);
        assert!(inspect_wps_extension(&mut bad_continue.as_slice()).is_err());

        // 3. Unknown WPS record (e.g. 0x0FF8) is still rejected
        let mut unknown = build_wps_ext(64, 1);
        let eof_pos = unknown.len() - 4;
        unknown.splice(eof_pos..eof_pos, [0xf8, 0x0f, 4, 0, 1, 2, 3, 4]);
        assert!(inspect_wps_extension(&mut unknown.as_slice()).is_err());

        // 4. Non-sequential sheet index in 0x0FF7 is rejected
        let mut bad_sheet_idx = build_wps_ext(64, 2);
        let second_ff7_body = bad_sheet_idx.len() - 4 - 12;
        bad_sheet_idx[second_ff7_body..second_ff7_body + 2].copy_from_slice(&5u16.to_le_bytes());
        assert!(inspect_wps_extension(&mut bad_sheet_idx.as_slice()).is_err());

        // 5. Trailing data after EOF is rejected
        let mut trailing = build_wps_ext(64, 1);
        push_rec(&mut trailing, 0x000a, &[]);
        assert!(inspect_wps_extension(&mut trailing.as_slice()).is_err());

        // 6. Zero-length CONTINUE is rejected
        let mut empty_cont = Vec::new();
        push_rec(&mut empty_cont, 0x0809, &[0; 16]);
        let mut head = vec![0u8; MAX_BIFF8_RECORD];
        head[4..6].copy_from_slice(&1264u16.to_le_bytes());
        push_rec(&mut empty_cont, 0x0ffb, &head);
        push_rec(&mut empty_cont, 0x003c, &[]);
        push_rec(&mut empty_cont, 0x003c, &vec![0u8; 1894]);
        push_rec(&mut empty_cont, 0x000a, &[]);
        assert!(inspect_wps_extension(&mut empty_cont.as_slice()).is_err());
    }
}
