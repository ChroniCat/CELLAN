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

// WPS writes an extra BIFF-framed root stream alongside the Workbook stream.
// Unrecognized records in that stream could bind to individual cells.
pub(super) fn inspect_wps_extension(input: &mut impl Read) -> Result<()> {
    let mut input = io::BufReader::new(input);
    let mut header = [0u8; 4];
    let mut stage = 0;
    while input.read(&mut header[..1])? != 0 {
        input.read_exact(&mut header[1..])?;
        let tag = u16::from_le_bytes([header[0], header[1]]);
        let size = u16::from_le_bytes([header[2], header[3]]);
        stage = match (stage, tag, size) {
            (0, 0x0809, 16) => 1,
            (1, 0x0ffb, 518 | 526) => 2,
            (2, 0x0ff7, 12) => 2,
            (2, 0x000a, 0) => 3,
            _ => anyhow::bail!(
                "WPS 扩展流含未识别的记录 0x{tag:04X} 或长度 {size}，无法验证其中的位置引用"
            ),
        };
        ensure!(
            io::copy(&mut input.by_ref().take(size.into()), &mut io::sink())? == u64::from(size),
            "WPS 扩展流不完整"
        );
    }
    ensure!(stage == 3, "WPS 扩展流不完整");
    Ok(())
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
