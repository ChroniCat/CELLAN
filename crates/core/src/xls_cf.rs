//! BIFF8（`.xls`）条件格式（`CONDFMT 0x01B0`、`CF 0x01B1`、`CFEx 0x087B`）读写与兼容预检。
//!
//! - 读取：解析工作表顶层子流中的 `CONDFMT`/`CF` 以及 `fIsCF12 == 0` 的 `CFEx` 扩展记录
//!   （还原精确 24 位 RGB 颜色、`iPriority` 与 `fStopIfTrue`），支持 `CellIs` 全部 8 种比较
//!   与 `Expr` 公式规则（含相对引用 `PtgRefN`/`PtgAreaN`），以及 `Dxf` 的粗斜体、字色、纯色底色、
//!   四边边框（13 种线型与颜色）。
//! - 写入：将模型中所有可无损表达的 `CellIs`/`Expr` 规则编码为标准 MS-XLS `CONDFMT` + `CF` +
//!   `CFEx (fIsCF12=0)` 记录（与 WPS 12.0 及 Excel 16.0 二进制布局一致）。
//! - 诚实降级：`CondFmt12 (0x0879)`、`CF12 (0x087A)`、`CFEx (fIsCF12 != 0)`、现代规则
//!   （色阶/数据条/图标集/前N项/重复值/高于平均值/文本/日期/空值/错误）以及未建模的 `Dxf`
//!   属性（自定义字体名/数字格式/字号/下划线/删除线/对齐/保护/对角边框/图案填充）绝不静默丢弃。

use crate::cf::{CfBlock, CfKind, CfOp, CfRule, CfSheet, Dxf, DxfBorder};
use crate::model::{Sheet, Workbook};
use crate::xls_formula::{Compiler, DecodeContext, DecodeScratch, Externs, NameSpace};
use anyhow::{Result, anyhow, bail, ensure};
use std::collections::HashMap;

pub(crate) const CONDFMT: u16 = 0x01B0;
pub(crate) const CF: u16 = 0x01B1;
pub(crate) const CONDFMT12: u16 = 0x0879;
pub(crate) const CF12: u16 = 0x087A;
pub(crate) const CFEX: u16 = 0x087B;

const BOF: u16 = 0x0809;
const EOF: u16 = 0x000A;
const CONTINUE: u16 = 0x003C;

const MAX_BIFF_BODY: usize = 8224;
const BIFF8_MAX_ROW: u32 = 65_535;
const BIFF8_MAX_COL: u32 = 255;
const XLSX_MAX_ROW: u32 = 1_048_575;
const XLSX_MAX_COL: u32 = 16_383;
const MAX_CONDFMT_BLOCKS: usize = 32_767;
/// MS-XLS §2.4.58: `CondFmt.ccf` MUST be in `1..=3`.
/// Classic blocks with >3 rules are chunked across multiple `CONDFMT` records
/// (each with `1 <= ccf <= 3` and distinct `nid`), accepted cleanly by both Excel 16.0 and WPS 12.0.
const MAX_CF_RULES_PER_CONDFMT: usize = 3;
const MAX_RANGES_PER_CONDFMT: usize = (MAX_BIFF_BODY - 14) / 8; // 1026

const FLAG_NFMT: u32 = 1 << 25;
const FLAG_FONT: u32 = 1 << 26;
const FLAG_ALIGN: u32 = 1 << 27;
const FLAG_BORD: u32 = 1 << 28;
const FLAG_PATT: u32 = 1 << 29;
const FLAG_PROT: u32 = 1 << 30;
const FLAG_UNUSED_HI: u32 = 1 << 31;

const FLAG_BORD_LEFT_UNUSED: u32 = 1 << 10;
const FLAG_BORD_RIGHT_UNUSED: u32 = 1 << 11;
const FLAG_BORD_TOP_UNUSED: u32 = 1 << 12;
const FLAG_BORD_BOT_UNUSED: u32 = 1 << 13;
const FLAG_BORD_DIAG_TLBR_UNUSED: u32 = 1 << 14;
const FLAG_BORD_DIAG_BLTR_UNUSED: u32 = 1 << 15;

const FLAG_PATT_STYLE_UNUSED: u32 = 1 << 16;
const FLAG_PATT_FG_UNUSED: u32 = 1 << 17;
const FLAG_PATT_BG_UNUSED: u32 = 1 << 18;

const DXFN_FLAGS1_BASE: u32 = FLAG_UNUSED_HI | 0x003F_FFFF;
const DXFN_FLAGS2_BASE: u16 = 0x8002;

const DXF_FONT_LEN: usize = 118;
const DXF_ALIGN_LEN: usize = 8;
const DXF_BORD_LEN: usize = 8;
const DXF_PATT_LEN: usize = 4;
const DXF_PROT_LEN: usize = 2;

const ICV_AUTO_FG: u16 = 64;
const ICV_AUTO_BG: u16 = 65;

const XFPROP_FILL_FG: u16 = 4;
const XFPROP_FILL_BG: u16 = 5;
const XFPROP_BORD_TOP: u16 = 7;
const XFPROP_BORD_BOT: u16 = 8;
const XFPROP_BORD_LEFT: u16 = 9;
const XFPROP_BORD_RIGHT: u16 = 10;
const XFPROP_FONT_COLOR: u16 = 13;

#[inline]
fn u16le(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

#[inline]
fn u32le(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
fn i32le(b: &[u8], at: usize) -> Option<i32> {
    u32le(b, at).map(|v| v as i32)
}

#[inline]
fn cp_to_op(cp: u8) -> Option<CfOp> {
    Some(match cp {
        1 => CfOp::Between,
        2 => CfOp::NotBetween,
        3 => CfOp::Equal,
        4 => CfOp::NotEqual,
        5 => CfOp::Greater,
        6 => CfOp::Less,
        7 => CfOp::GreaterEq,
        8 => CfOp::LessEq,
        _ => return None,
    })
}

#[inline]
fn op_to_cp(op: CfOp) -> u8 {
    match op {
        CfOp::Between => 1,
        CfOp::NotBetween => 2,
        CfOp::Equal => 3,
        CfOp::NotEqual => 4,
        CfOp::Greater => 5,
        CfOp::Less => 6,
        CfOp::GreaterEq => 7,
        CfOp::LessEq => 8,
    }
}

#[inline]
fn op_needs_pair(op: CfOp) -> bool {
    matches!(op, CfOp::Between | CfOp::NotBetween)
}

/// 将 OOXML 边框线型名映射为 BIFF8 4-bit 线型码（1..=13）。
fn ooxml_border_to_biff(name: &str) -> Option<u8> {
    Some(match name {
        "none" | "" => 0,
        "thin" => 1,
        "medium" => 2,
        "dashed" => 3,
        "dotted" => 4,
        "thick" => 5,
        "double" => 6,
        "hair" => 7,
        "mediumDashed" => 8,
        "dashDot" => 9,
        "mediumDashDot" => 10,
        "dashDotDot" => 11,
        "mediumDashDotDot" => 12,
        "slantDashDot" => 13,
        _ => return None,
    })
}

fn biff_border_to_ooxml(code: u8) -> Option<&'static str> {
    if !(1..=13).contains(&code) {
        return None;
    }
    let mapped = crate::xls_style::map_border(code);
    Some(crate::style::Border::ooxml_name(mapped))
}

#[inline]
fn decode_ref8u(b: &[u8], at: usize) -> Option<(u32, u32, u32, u32)> {
    let r1 = u32::from(u16le(b, at)?);
    let r2 = u32::from(u16le(b, at + 2)?);
    let c1 = u32::from(u16le(b, at + 4)?);
    let c2 = u32::from(u16le(b, at + 6)?);
    if r1 <= r2 && c1 <= c2 && c2 <= BIFF8_MAX_COL {
        Some((r1, c1, r2, c2))
    } else {
        None
    }
}

#[inline]
fn push_ref8u(out: &mut Vec<u8>, (r1, c1, r2, c2): (u32, u32, u32, u32)) {
    out.extend_from_slice(&(r1 as u16).to_le_bytes());
    out.extend_from_slice(&(r2 as u16).to_le_bytes());
    out.extend_from_slice(&(c1 as u16).to_le_bytes());
    out.extend_from_slice(&(c2 as u16).to_le_bytes());
}

struct ParsedCondFmt {
    ccf: usize,
    nid: u16,
    ranges: Vec<(u32, u32, u32, u32)>,
}

fn parse_condfmt(body: &[u8]) -> Option<ParsedCondFmt> {
    if body.len() < 14 {
        return None;
    }
    let ccf = usize::from(u16le(body, 0)?);
    if !(1..=MAX_CF_RULES_PER_CONDFMT).contains(&ccf) {
        return None;
    }
    let flags = u16le(body, 2)?;
    let nid = flags >> 1;
    let _bbox = decode_ref8u(body, 4)?;
    let cref = usize::from(u16le(body, 12)?);
    if cref == 0 || body.len() != 14 + cref.checked_mul(8)? {
        return None;
    }
    let mut ranges = Vec::with_capacity(cref);
    for k in 0..cref {
        ranges.push(decode_ref8u(body, 14 + k * 8)?);
    }
    Some(ParsedCondFmt { ccf, nid, ranges })
}

/// 校验并计算单条 BIFF8 `CFParsedFormula` (`rgce`) 中当前记号的字节长度。
/// 不允许 `PtgExp`/`PtgTbl`/`PtgArray`（`CFParsedFormula` 无尾部 `rgcb`）或未知/截断记号。
fn cf_token_len(tokens: &[u8]) -> Option<usize> {
    let ptg = *tokens.first()?;
    let need = match ptg {
        0x03..=0x16 => 1, // operators, PtgParen, PtgMissArg
        0x17 => {
            // PtgStr: ptg(1) + cch(1) + flags(1) + chars
            let cch = usize::from(*tokens.get(1)?);
            let flags = *tokens.get(2)?;
            if flags > 1 {
                return None;
            }
            3 + cch.checked_mul(1 + usize::from(flags))?
        }
        0x19 => {
            // PtgAttr: ptg(1) + grbit(1) + wAttr(2) [+ jump table for bitAttrChoose]
            let grbit = *tokens.get(1)?;
            let w_attr = usize::from(u16le(tokens, 2)?);
            if grbit & 0x04 != 0 {
                4 + (w_attr + 1).checked_mul(2)?
            } else {
                4
            }
        }
        0x1C | 0x1D => 2, // PtgErr, PtgBool
        0x1E => 3,        // PtgInt
        0x1F => 9,        // PtgNum
        0x20..=0x7F => {
            let base = (ptg & 0x1F) | 0x20;
            match base {
                0x21 => 3,        // PtgFunc
                0x22 => 4,        // PtgFuncVar
                0x23 => 5,        // PtgName
                0x24 => 5,        // PtgRef
                0x25 => 9,        // PtgArea
                0x26..=0x28 => 7, // PtgMemArea, PtgMemErr, PtgMemNoMem
                0x29 => 3,        // PtgMemFunc
                0x2A => 5,        // PtgRefErr
                0x2B => 9,        // PtgAreaErr
                0x2C => 5,        // PtgRefN
                0x2D => 9,        // PtgAreaN
                0x2E | 0x2F => 3, // PtgMemAreaN, PtgMemNoMemN
                0x39 => 7,        // PtgNameX
                0x3A | 0x3C => 7, // PtgRef3d, PtgRefErr3d
                0x3B | 0x3D => 11, // PtgArea3d, PtgAreaErr3d
                _ => return None,
            }
        }
        _ => return None,
    };
    (need <= tokens.len()).then_some(need)
}

fn cf_tokens_supported(mut tokens: &[u8]) -> bool {
    while !tokens.is_empty() {
        let Some(n) = cf_token_len(tokens) else {
            return false;
        };
        tokens = &tokens[n..];
    }
    true
}

/// 把 `Compiler` 生成的 `PtgRef`/`PtgArea` 中带相对标志的引用转为 `CFParsedFormula`
/// 所要求的 `PtgRefN`/`PtgAreaN`（相对 `origin` 偏移），与 `xls_validation::relative_refs` 一致。
fn relative_refs(bytes: &mut [u8], origin: (u32, u32)) -> Result<()> {
    let mut rest = bytes;
    while !rest.is_empty() {
        let len = cf_token_len(rest).ok_or_else(|| anyhow!("条件格式含 BIFF8 不支持的公式记号"))?;
        let (token, after) = rest.split_at_mut(len);
        rest = after;
        let base = token[0] & 0x1F;
        let n = match base {
            4 if token[0] >= 0x20 => 1, // PtgRef
            5 if token[0] >= 0x20 => 2, // PtgArea
            _ => continue,
        };
        if (0..n).all(|i| token[1 + 2 * n + 2 * i + 1] & 0xC0 == 0) {
            continue;
        }
        token[0] += 8; // PtgRef -> PtgRefN, PtgArea -> PtgAreaN (保留 R/V/A 类)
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

/// 计算 `DXFN`（`flags1` + 可选块）的数据长度（不含 6 字节 `flags1+flags2` 头）。
/// 若含变长 `fNfmt` 则返回 `None`。
fn dxfn_blocks_len(flags1: u32) -> Option<usize> {
    if flags1 & FLAG_NFMT != 0 {
        return None;
    }
    let mut len = 0usize;
    if flags1 & FLAG_FONT != 0 {
        len += DXF_FONT_LEN;
    }
    if flags1 & FLAG_ALIGN != 0 {
        len += DXF_ALIGN_LEN;
    }
    if flags1 & FLAG_BORD != 0 {
        len += DXF_BORD_LEN;
    }
    if flags1 & FLAG_PATT != 0 {
        len += DXF_PATT_LEN;
    }
    if flags1 & FLAG_PROT != 0 {
        len += DXF_PROT_LEN;
    }
    Some(len)
}

/// 解析 `DXFN`（`flags1(4) + flags2(2) + 可选块`）到 `Dxf`。
/// 返回 `(dxf, modeled, consumed_bytes)`；若长度截断或含变长 `fNfmt` 则返回 `None`。
fn parse_dxfn(
    data: &[u8],
    palette: &[[u8; 3]; 64],
    in_cfex: bool,
) -> Option<(Dxf, bool, usize)> {
    if data.len() < 6 {
        return None;
    }
    let flags1 = u32le(data, 0)?;
    let _flags2 = u16le(data, 4)?;
    let blocks_len = dxfn_blocks_len(flags1)?;
    let total = 6 + blocks_len;
    if data.len() < total {
        return None;
    }

    let mut dxf = Dxf::default();
    let mut modeled = true;
    let mut off = 6usize;

    // 1. DXFFnt (118B)
    if flags1 & FLAG_FONT != 0 {
        let fb = &data[off..off + DXF_FONT_LEN];
        off += DXF_FONT_LEN;
        // Excel 16.0 在未修改字体名时仅把 fb[0] 置 0，fb[1..64] 可能残留堆字节，不能检查 fb[1..64]。
        if fb[0] != 0 {
            modeled = false;
        }
        let dy_height = i32le(fb, 64)?;
        if dy_height != -1 {
            modeled = false;
        }
        let grbit = u32le(fb, 68)?;
        let bls = u16le(fb, 72)?;
        let icv = i32le(fb, 80)?;
        let grbit_mod = u32le(fb, 88)?;
        let sss_mod = u32le(fb, 92)?;
        let uls_mod = u32le(fb, 96)?;

        if sss_mod == 0 || uls_mod == 0 {
            modeled = false;
        }
        // WPS 12.0 在 CFEx 的 DXFFnt 副本里写 grbit_mod=0x01010101（bit7=0 但 grbit.bit7=0 未设删除线）。
        let wps_cfex_strike_quirk = in_cfex && grbit_mod == 0x0101_0101 && (grbit & 0x80) == 0;
        if (grbit_mod & 0x80) == 0 && !wps_cfex_strike_quirk {
            modeled = false;
        }
        if (grbit_mod & 0x02) == 0 {
            let bold = bls >= 700;
            let italic = (grbit & 0x02) != 0;
            if !bold && !italic {
                // 显式强制 Regular（取消基础粗/斜体），Dxf::bold/italic 布尔无法表达
                modeled = false;
            } else {
                dxf.bold = bold;
                dxf.italic = italic;
            }
        }
        if icv != -1 {
            if (0..64).contains(&icv) {
                dxf.color = Some(palette[icv as usize]);
            } else {
                modeled = false;
            }
        }
    }

    // 2. DXFAlc (8B) — Dxf 不建模对齐
    if flags1 & FLAG_ALIGN != 0 {
        off += DXF_ALIGN_LEN;
        modeled = false;
    }

    // 3. DXFBdr (8B)
    if flags1 & FLAG_BORD != 0 {
        let bb = &data[off..off + DXF_BORD_LEN];
        off += DXF_BORD_LEN;
        let w0 = u16le(bb, 0)?;
        let w1 = u16le(bb, 2)?;
        let d2 = u32le(bb, 4)?;
        if (flags1 & (FLAG_BORD_DIAG_TLBR_UNUSED | FLAG_BORD_DIAG_BLTR_UNUSED))
            != (FLAG_BORD_DIAG_TLBR_UNUSED | FLAG_BORD_DIAG_BLTR_UNUSED)
        {
            modeled = false;
        }
        let side_flags = [
            FLAG_BORD_LEFT_UNUSED,
            FLAG_BORD_RIGHT_UNUSED,
            FLAG_BORD_TOP_UNUSED,
            FLAG_BORD_BOT_UNUSED,
        ];
        let side_styles = [
            (w0 & 0x0F) as u8,
            ((w0 >> 4) & 0x0F) as u8,
            ((w0 >> 8) & 0x0F) as u8,
            ((w0 >> 12) & 0x0F) as u8,
        ];
        let side_icvs = [
            w1 & 0x7F,
            (w1 >> 7) & 0x7F,
            (d2 & 0x7F) as u16,
            ((d2 >> 7) & 0x7F) as u16,
        ];
        let mut border = DxfBorder::default();
        let mut any_side = false;
        for s in 0..4 {
            if (flags1 & side_flags[s]) == 0 {
                let code = side_styles[s];
                let Some(style_name) = biff_border_to_ooxml(code) else {
                    // 含显式清空边框（dg=0）或未知线型码
                    modeled = false;
                    continue;
                };
                let icv = side_icvs[s];
                let rgb = if (icv as usize) < 64 {
                    palette[icv as usize]
                } else if icv == ICV_AUTO_FG || icv == ICV_AUTO_BG || icv == 0x7F {
                    [0, 0, 0]
                } else {
                    modeled = false;
                    [0, 0, 0]
                };
                border.sides[s] = Some((style_name.to_owned(), rgb));
                any_side = true;
            }
        }
        if any_side {
            dxf.border = Some(border);
        }
    }

    // 4. DXFPat (4B) — 实测 Excel 16.0 与 WPS 12.0 均把纯色底色放在 icvBg
    if flags1 & FLAG_PATT != 0 {
        let pb = &data[off..off + DXF_PATT_LEN];
        off += DXF_PATT_LEN;
        let w0 = u16le(pb, 0)?;
        let w1 = u16le(pb, 2)?;
        let fls = ((w0 >> 10) & 0x3F) as u8;
        let icv_fg = w1 & 0x7F;
        let icv_bg = (w1 >> 7) & 0x7F;
        let style_mod = (flags1 & FLAG_PATT_STYLE_UNUSED) == 0;
        let fg_mod = (flags1 & FLAG_PATT_FG_UNUSED) == 0;
        let bg_mod = (flags1 & FLAG_PATT_BG_UNUSED) == 0;

        if style_mod && fls != 1 {
            // 非纯色图案（斜线/网格）或显式清除填充（fls=0）
            modeled = false;
        }
        let fg_is_auto = icv_fg == ICV_AUTO_FG || icv_fg == ICV_AUTO_BG || icv_fg == 0x7F;
        let bg_is_auto = icv_bg == ICV_AUTO_FG || icv_bg == ICV_AUTO_BG || icv_bg == 0x7F;
        if bg_mod {
            if (icv_bg as usize) < 64 {
                dxf.fill = Some(palette[icv_bg as usize]);
            } else if !bg_is_auto {
                modeled = false;
            }
            if fg_mod && !fg_is_auto && (icv_fg as usize) < 64 && palette[icv_fg as usize] != palette[(icv_bg as usize).min(63)] {
                modeled = false;
            }
        } else if fg_mod {
            if (icv_fg as usize) < 64 && (!style_mod || fls == 1) {
                dxf.fill = Some(palette[icv_fg as usize]);
            } else if !fg_is_auto {
                modeled = false;
            }
        }
    }

    // 5. DXFProt (2B) — Dxf 不建模保护
    if flags1 & FLAG_PROT != 0 {
        off += DXF_PROT_LEN;
        modeled = false;
    }

    debug_assert_eq!(off, total);
    Some((dxf, modeled, total))
}

struct ParsedCf<'a> {
    ct: u8,
    cp: u8,
    dxf: Dxf,
    modeled: bool,
    f1: &'a [u8],
    f2: &'a [u8],
}

fn parse_cf<'a>(body: &'a [u8], palette: &[[u8; 3]; 64]) -> Option<ParsedCf<'a>> {
    if body.len() < 12 {
        return None;
    }
    let ct = body[0];
    let cp = body[1];
    let cbf1 = usize::from(u16le(body, 2)?);
    let cbf2 = usize::from(u16le(body, 4)?);
    let (dxf, dxf_modeled, dxf_len) = parse_dxfn(&body[6..], palette, false)?;
    let f1_start = 6 + dxf_len;
    let f2_start = f1_start.checked_add(cbf1)?;
    let end = f2_start.checked_add(cbf2)?;
    if end != body.len() {
        return None;
    }
    let f1 = &body[f1_start..f2_start];
    let f2 = &body[f2_start..end];

    let op_ok = match ct {
        1 => cp_to_op(cp).is_some_and(|op| !f1.is_empty() && (op_needs_pair(op) == !f2.is_empty())),
        2 => cp == 0 && !f1.is_empty() && f2.is_empty(),
        _ => false,
    };
    let formulas_ok = cf_tokens_supported(f1) && cf_tokens_supported(f2);
    Some(ParsedCf {
        ct,
        cp,
        dxf,
        modeled: dxf_modeled && op_ok && formulas_ok,
        f1,
        f2,
    })
}

struct ParsedCfEx {
    nid: u16,
    icf: u16,
    cp: u8,
    template: u8,
    priority: u16,
    stop: bool,
    modeled: bool,
    color_overrides: Vec<(u16, [u8; 3])>,
}

fn parse_cfex_non_cf12(
    body: &[u8],
    palette: &[[u8; 3]; 64],
    theme_palette: &[[u8; 3]],
) -> Option<ParsedCfEx> {
    // FrtRefHeaderU(12) + fIsCF12(4) + CFExNonCF12 fixed(10) = 26 bytes
    if body.len() < 26 || u16le(body, 0) != Some(CFEX) {
        return None;
    }
    let f_is_cf12 = u32le(body, 12)?;
    if f_is_cf12 != 0 {
        return None;
    }
    let nid = u16le(body, 16)?;
    let icf = u16le(body, 18)?;
    let cp = body[20];
    let template = body[21];
    let priority = u16le(body, 22)?;
    let grbit = body[24];
    let stop = (grbit & 0x02) != 0;
    let f_has_dxf = body[25];
    if f_has_dxf > 1 {
        return None;
    }
    let mut modeled = template <= 1;
    let mut off = 26usize;
    let mut color_overrides = Vec::new();

    if f_has_dxf == 1 {
        let cb_dxf = usize::try_from(u32le(body, off)?).ok()?;
        off += 4;
        let dxf_end = off.checked_add(cb_dxf)?;
        if dxf_end > body.len() {
            return None;
        }
        let dxf_slice = &body[off..dxf_end];
        if !dxf_slice.is_empty() {
            let Some((_, dxfn_modeled, dxfn_len)) = parse_dxfn(dxf_slice, palette, true) else {
                return Some(ParsedCfEx {
                    nid,
                    icf,
                    cp,
                    template,
                    priority,
                    stop,
                    modeled: false,
                    color_overrides,
                });
            };
            modeled &= dxfn_modeled;
            let tail = &dxf_slice[dxfn_len..];
            if !tail.is_empty() {
                // XFProps 头：unused(2) + reserved(2, 0xFFFF) + reserved(2) + cprops(2)
                if tail.len() < 8 {
                    return None;
                }
                let cprops = usize::from(u16le(tail, 6)?);
                let mut at = 8usize;
                for _ in 0..cprops {
                    let prop_type = u16le(tail, at)?;
                    let cb = usize::from(u16le(tail, at + 2)?);
                    if cb < 4 || at.checked_add(cb)? > tail.len() {
                        return None;
                    }
                    let prop = &tail[at..at + cb];
                    at += cb;
                    let is_modeled_color = matches!(
                        prop_type,
                        XFPROP_FILL_FG
                            | XFPROP_FILL_BG
                            | XFPROP_BORD_TOP
                            | XFPROP_BORD_BOT
                            | XFPROP_BORD_LEFT
                            | XFPROP_BORD_RIGHT
                            | XFPROP_FONT_COLOR
                    );
                    if !is_modeled_color || cb != 20 {
                        modeled = false;
                        continue;
                    }
                    let xclr_type = u16le(prop, 4)?;
                    let tint = u16le(prop, 6)? as i16;
                    let apply_tint = |rgb: [u8; 3]| -> [u8; 3] {
                        if tint == 0 {
                            rgb
                        } else {
                            crate::style_theme::tint_rgb(
                                rgb,
                                tint as f32 / if tint < 0 { 32768.0 } else { 32767.0 },
                            )
                        }
                    };
                    match xclr_type {
                        2 => {
                            let rgb = apply_tint([prop[8], prop[9], prop[10]]);
                            color_overrides.push((prop_type, rgb));
                        }
                        1 => {
                            let idx = u32le(prop, 8)? as usize;
                            if idx < 64 {
                                color_overrides.push((prop_type, apply_tint(palette[idx])));
                            } else if idx != usize::from(ICV_AUTO_FG) && idx != usize::from(ICV_AUTO_BG) {
                                modeled = false;
                            }
                        }
                        0 => {} // automatic
                        3 => {
                            let pal = if theme_palette.is_empty() {
                                &crate::style_theme::DEFAULT_THEME_PALETTE[..]
                            } else {
                                theme_palette
                            };
                            if let Some(idx_u8) = u32le(prop, 8).and_then(|v| u8::try_from(v).ok())
                                && let Some(&base) = pal.get(crate::style_theme::scheme_index(idx_u8))
                            {
                                color_overrides.push((prop_type, apply_tint(base)));
                            } else {
                                modeled = false;
                            }
                        }
                        _ => {
                            modeled = false;
                        }
                    }
                }
                if at != tail.len() {
                    modeled = false;
                }
            }
        }
        off = dxf_end;
    }

    // 尾部 TemplateParm：cbTemplateParm(1) + rgbTemplateParm(cbTemplateParm)
    let rem = body.get(off..)?;
    if rem.is_empty() || 1 + usize::from(rem[0]) != rem.len() {
        return None;
    }
    Some(ParsedCfEx {
        nid,
        icf,
        cp,
        template,
        priority,
        stop,
        modeled,
        color_overrides,
    })
}

/// 判断单条 BIFF8 条件格式记录是否已被 CELLAN 完整建模。
///
/// - `CONDFMT (0x01B0)`：检查范围列表完整性与 BIFF8 坐标边界。
/// - `CF (0x01B1)`：仅接受 `CellIs`/`Expr`、可建模的 `DXFN`（无自定义数字格式/对齐/保护/字号/
///   下划线/删除线/对角边框/非纯色图案）与可解码的 `rgce`。
/// - `CFEX (0x087B)`：仅接受 `fIsCF12 == 0`、`iTemplate <= 1` 且不含未建模 `XFProp` 的伴随扩展。
/// - `CONDFMT12 (0x0879)` / `CF12 (0x087A)` / `CFEX (fIsCF12 != 0)`：始终返回 `false`。
pub(crate) fn is_modeled_cf_record(tag: u16, body: &[u8]) -> bool {
    match tag {
        CONDFMT => parse_condfmt(body).is_some(),
        CF => parse_cf(body, &crate::xls_style::DEFAULT_PALETTE).is_some_and(|p| p.modeled),
        CFEX => parse_cfex_non_cf12(
            body,
            &crate::xls_style::DEFAULT_PALETTE,
            &crate::style_theme::DEFAULT_THEME_PALETTE,
        )
        .is_some_and(|p| p.modeled),
        CONDFMT12 | CF12 => false,
        _ => false,
    }
}

/// 从 `CF (0x01B1)` 记录体中提取待安全预检（`rgce_is_passive`）的公式记号切片。
/// 对 `CONDFMT` 和 `fIsCF12 == 0` 的 `CFEX` 返回 `Some(vec![])`；对截断、含变长 `fNfmt` 或
/// 不可解析的 `CF` 记录返回 `None`。
pub(crate) fn formula_tokens(tag: u16, body: &[u8]) -> Option<Vec<&[u8]>> {
    match tag {
        CF => {
            if body.len() < 12 {
                return None;
            }
            let cbf1 = usize::from(u16le(body, 2)?);
            let cbf2 = usize::from(u16le(body, 4)?);
            let flags1 = u32le(body, 6)?;
            let dxf_len = dxfn_blocks_len(flags1)?;
            let f1_start = 12 + dxf_len;
            let f2_start = f1_start.checked_add(cbf1)?;
            let end = f2_start.checked_add(cbf2)?;
            if end != body.len() {
                return None;
            }
            let mut out = Vec::with_capacity(2);
            if cbf1 > 0 {
                out.push(&body[f1_start..f2_start]);
            }
            if cbf2 > 0 {
                out.push(&body[f2_start..end]);
            }
            Some(out)
        }
        CONDFMT => Some(Vec::new()),
        CFEX if body.len() >= 16 && u32le(body, 12) == Some(0) => Some(Vec::new()),
        _ => None,
    }
}

/// 跨记录追踪单张工作表中的 `CONDFMT`/`CF` 配对完整性（可选供预检使用）。
#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct Collection {
    pending_cf: usize,
}

#[allow(dead_code)]
impl Collection {
    pub(crate) fn observe(&mut self, tag: u16, body: &[u8]) -> bool {
        match tag {
            CONDFMT => {
                if self.pending_cf != 0 {
                    self.pending_cf = 0;
                    return false;
                }
                match parse_condfmt(body) {
                    Some(cf) => {
                        self.pending_cf = cf.ccf;
                        true
                    }
                    None => false,
                }
            }
            CF => {
                if self.pending_cf == 0 {
                    return false;
                }
                self.pending_cf -= 1;
                is_modeled_cf_record(CF, body)
            }
            CFEX => is_modeled_cf_record(CFEX, body),
            CONDFMT12 | CF12 => false,
            EOF => {
                let ok = self.pending_cf == 0;
                self.pending_cf = 0;
                ok
            }
            _ => true,
        }
    }
}

/// 解码单张工作表子流（顶层 `depth == 1`，忽略嵌套图表子流）中的全部条件格式。
/// 返回 `(CfSheet, all_modeled)`；即使存在未建模的 `CF12`/`CFEx`，已建模的传统规则仍会尽量解码。
pub(crate) fn decode_sheet_cf(
    sheet_stream: &[u8],
    palette: &[[u8; 3]; 64],
    theme_palette: &[[u8; 3]],
    formula_ctx: &DecodeContext,
) -> (CfSheet, bool) {
    let mut cf_sheet = CfSheet::default();
    let mut all_modeled = true;
    let mut scratch = DecodeScratch::new();

    // 若切片以 BOF 开头，depth 从 0 -> 1 并在配对 EOF 处结束；否则按裸记录流处理（depth=1）。
    let starts_with_bof = sheet_stream.len() >= 4 && u16le(sheet_stream, 0) == Some(BOF);
    let mut depth: u32 = if starts_with_bof { 0 } else { 1 };

    struct ActiveBlock {
        nid: u16,
        expected: usize,
        seen: usize,
        block_idx: usize,
        anchor: (u32, u32),
        valid: bool,
    }
    let mut active: Option<ActiveBlock> = None;
    // (nid, icf) -> (block_idx, rule_idx, dxf_idx, expected_ct, expected_cp)
    let mut rule_lookup: HashMap<(u16, u16), (usize, usize, usize, u8, u8)> = HashMap::new();
    let mut next_priority: u32 = 1;

    let mut pos = 0usize;
    while pos + 4 <= sheet_stream.len() {
        let tag = u16le(sheet_stream, pos).unwrap();
        let len = usize::from(u16le(sheet_stream, pos + 2).unwrap());
        if tag == 0 && len == 0 && sheet_stream[pos..].iter().all(|&b| b == 0) {
            break;
        }
        let body_start = pos + 4;
        let Some(body_end) = body_start.checked_add(len).filter(|&e| e <= sheet_stream.len()) else {
            all_modeled = false;
            break;
        };
        let body = &sheet_stream[body_start..body_end];
        pos = body_end;

        if tag == BOF {
            depth += 1;
            continue;
        }
        if tag == EOF {
            depth = depth.saturating_sub(1);
            if starts_with_bof && depth == 0 {
                break;
            }
            continue;
        }
        if depth != 1 {
            continue;
        }

        match tag {
            CONDFMT => {
                let mut combined: Option<Vec<u8>> = None;
                while pos + 4 <= sheet_stream.len() && u16le(sheet_stream, pos) == Some(CONTINUE) {
                    let Some(cont_len) = u16le(sheet_stream, pos + 2).map(usize::from) else {
                        break;
                    };
                    let cont_start = pos + 4;
                    let Some(cont_end) = cont_start
                        .checked_add(cont_len)
                        .filter(|&e| e <= sheet_stream.len())
                    else {
                        all_modeled = false;
                        break;
                    };
                    let buf = combined.get_or_insert_with(|| body.to_vec());
                    buf.extend_from_slice(&sheet_stream[cont_start..cont_end]);
                    pos = cont_end;
                }
                let full_body = combined.as_deref().unwrap_or(body);
                if let Some(prev) = active.take()
                    && prev.seen != prev.expected
                {
                    all_modeled = false;
                }
                match parse_condfmt(full_body) {
                    Some(parsed) => {
                        let anchor = (parsed.ranges[0].0, parsed.ranges[0].1);
                        let block_idx = cf_sheet.blocks.len();
                        cf_sheet.blocks.push(CfBlock {
                            ranges: parsed.ranges,
                            rules: Vec::with_capacity(parsed.ccf),
                            pivot: false,
                        });
                        active = Some(ActiveBlock {
                            nid: parsed.nid,
                            expected: parsed.ccf,
                            seen: 0,
                            block_idx,
                            anchor,
                            valid: true,
                        });
                    }
                    None => {
                        all_modeled = false;
                        active = None;
                    }
                }
            }
            CF => {
                let Some(act) = active.as_mut() else {
                    all_modeled = false;
                    continue;
                };
                if act.seen >= act.expected {
                    all_modeled = false;
                    continue;
                }
                let icf = act.seen as u16;
                act.seen += 1;
                let Some(parsed) = parse_cf(body, palette) else {
                    all_modeled = false;
                    act.valid = false;
                    continue;
                };
                if !parsed.modeled {
                    all_modeled = false;
                }
                let decode_formula = |tokens: &[u8], scratch: &mut DecodeScratch| -> Option<String> {
                    if tokens.is_empty() {
                        return Some(String::new());
                    }
                    let text = formula_ctx
                        .decode_rgce(tokens, &[], act.anchor, None, scratch)
                        .ok()?;
                    let stripped = text.strip_prefix('=').unwrap_or(&text);
                    Some(stripped.to_owned())
                };
                let kind = match parsed.ct {
                    1 => {
                        let Some(op) = cp_to_op(parsed.cp) else {
                            all_modeled = false;
                            continue;
                        };
                        let Some(a) = decode_formula(parsed.f1, &mut scratch) else {
                            all_modeled = false;
                            continue;
                        };
                        let b = if op_needs_pair(op) {
                            let Some(s) = decode_formula(parsed.f2, &mut scratch) else {
                                all_modeled = false;
                                continue;
                            };
                            s
                        } else {
                            String::new()
                        };
                        let dxf_idx = cf_sheet.dxfs.len();
                        cf_sheet.dxfs.push(parsed.dxf);
                        CfKind::CellIs { op, a, b, dxf: dxf_idx }
                    }
                    2 => {
                        let Some(formula) = decode_formula(parsed.f1, &mut scratch) else {
                            all_modeled = false;
                            continue;
                        };
                        let dxf_idx = cf_sheet.dxfs.len();
                        cf_sheet.dxfs.push(parsed.dxf);
                        CfKind::Expr { formula, dxf: dxf_idx }
                    }
                    _ => {
                        all_modeled = false;
                        continue;
                    }
                };
                let dxf_idx = cf_sheet.dxfs.len() - 1;
                let rule_idx = cf_sheet.blocks[act.block_idx].rules.len();
                let priority = next_priority;
                next_priority += 1;
                cf_sheet.blocks[act.block_idx].rules.push(CfRule {
                    kind,
                    // 无 CFEx 时遵循 BIFF8 传统语义（规则按序命中即停）；若有 CFEx 会立即覆盖
                    stop: true,
                    priority,
                });
                rule_lookup.insert((act.nid, icf), (act.block_idx, rule_idx, dxf_idx, parsed.ct, parsed.cp));
                if act.seen == act.expected {
                    active = None;
                }
            }
            CFEX => {
                if body.len() >= 16 && u32le(body, 12).is_some_and(|v| v != 0) {
                    // fIsCF12 != 0 -> 伴随 CF12（色阶/数据条/图标集等）
                    all_modeled = false;
                    cf_sheet.unknown_ext = true;
                    continue;
                }
                let Some(ext) = parse_cfex_non_cf12(body, palette, theme_palette) else {
                    all_modeled = false;
                    continue;
                };
                if !ext.modeled {
                    all_modeled = false;
                }
                if let Some(&(bi, ri, di, ct, cp)) = rule_lookup.get(&(ext.nid, ext.icf)) {
                    let template_matches = (ct == 1 && ext.template == 0 && ext.cp == cp)
                        || (ct == 2 && ext.template == 1 && ext.cp == 0);
                    if !template_matches {
                        all_modeled = false;
                    }
                    let rule = &mut cf_sheet.blocks[bi].rules[ri];
                    rule.stop = ext.stop;
                    if ext.priority > 0 {
                        rule.priority = u32::from(ext.priority);
                    }
                    if let Some(dxf) = cf_sheet.dxfs.get_mut(di) {
                        let has_fill_bg = ext.color_overrides.iter().any(|&(k, _)| k == XFPROP_FILL_BG);
                        for &(prop_type, rgb) in &ext.color_overrides {
                            match prop_type {
                                XFPROP_FILL_BG => dxf.fill = Some(rgb),
                                XFPROP_FILL_FG if !has_fill_bg => dxf.fill = Some(rgb),
                                XFPROP_FONT_COLOR => dxf.color = Some(rgb),
                                XFPROP_BORD_LEFT => {
                                    if let Some(side) = dxf.border.as_mut().and_then(|b| b.sides[0].as_mut()) {
                                        side.1 = rgb;
                                    }
                                }
                                XFPROP_BORD_RIGHT => {
                                    if let Some(side) = dxf.border.as_mut().and_then(|b| b.sides[1].as_mut()) {
                                        side.1 = rgb;
                                    }
                                }
                                XFPROP_BORD_TOP => {
                                    if let Some(side) = dxf.border.as_mut().and_then(|b| b.sides[2].as_mut()) {
                                        side.1 = rgb;
                                    }
                                }
                                XFPROP_BORD_BOT => {
                                    if let Some(side) = dxf.border.as_mut().and_then(|b| b.sides[3].as_mut()) {
                                        side.1 = rgb;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                } else {
                    all_modeled = false;
                }
            }
            CONDFMT12 | CF12 => {
                all_modeled = false;
                cf_sheet.unknown_ext = true;
            }
            _ => {}
        }
    }

    if let Some(prev) = active
        && prev.seen != prev.expected
    {
        all_modeled = false;
    }
    cf_sheet.blocks.retain(|b| !b.rules.is_empty());
    (cf_sheet, all_modeled)
}

fn biff8_range((r1, c1, r2, c2): (u32, u32, u32, u32)) -> Result<(u32, u32, u32, u32)> {
    ensure!(r1 <= r2 && c1 <= c2, "条件格式区域坐标无效");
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
        "条件格式区域超出 .xls 范围（上限 65536 行 × 256 列）"
    );
    Ok((r1, c1, r2, c2))
}

fn compile_cf_formula(
    text: &str,
    origin: (u32, u32),
    compiler: &mut Compiler<'_>,
) -> Result<Vec<u8>> {
    let trimmed = text.trim();
    ensure!(!trimmed.is_empty(), "条件格式公式为空");
    let clean = trimmed.strip_prefix('=').map(str::trim).unwrap_or(trimmed);
    ensure!(!clean.is_empty(), "条件格式公式为空");
    let expr = crate::formula::parse(clean)
        .map_err(|e| anyhow!("条件格式公式解析失败: {e:?}"))?;
    compiler.extra.clear();
    let mut tokens = compiler.compile(&expr)?;
    ensure!(
        compiler.extra.is_empty() && cf_tokens_supported(&tokens),
        "条件格式公式含 BIFF8 不支持的记号或数组常量"
    );
    relative_refs(&mut tokens, origin)?;
    ensure!(tokens.len() <= u16::MAX as usize, "条件格式公式超过长度上限");
    Ok(tokens)
}

/// 编码 `DXFN`（`flags1(4) + flags2(2) + 可选 Font/Bord/Patt`）以及 `CFEx` 所需的精确 24 位 RGB 属性列表。
fn encode_dxfn(
    dxf: &Dxf,
    palette_idx: &mut dyn FnMut([u8; 3]) -> u8,
) -> Result<(Vec<u8>, Vec<(u16, [u8; 3])>, bool)> {
    ensure!(dxf.font.is_none(), "条件格式自定义字体名无法无损写入 .xls");
    ensure!(dxf.num_fmt.is_none(), "条件格式数字格式无法无损写入 .xls");

    let has_font = dxf.bold || dxf.italic || dxf.color.is_some();
    let mut parsed_borders: [Option<(u8, [u8; 3])>; 4] = [None; 4];
    let mut has_bord = false;
    if let Some(border) = &dxf.border {
        for (i, side) in border.sides.iter().enumerate() {
            if let Some((style_name, rgb)) = side {
                let code = ooxml_border_to_biff(style_name)
                    .ok_or_else(|| anyhow!("条件格式含 .xls 不支持的边框线型: {style_name}"))?;
                if code != 0 {
                    parsed_borders[i] = Some((code, *rgb));
                    has_bord = true;
                }
            }
        }
    }
    let has_patt = dxf.fill.is_some();

    if !has_font && !has_bord && !has_patt {
        return Ok((vec![0u8; 6], Vec::new(), false));
    }

    let mut flags1 = DXFN_FLAGS1_BASE;
    let flags2 = DXFN_FLAGS2_BASE;
    let mut blocks = Vec::with_capacity(
        usize::from(has_font) * DXF_FONT_LEN
            + usize::from(has_bord) * DXF_BORD_LEN
            + usize::from(has_patt) * DXF_PATT_LEN,
    );
    let mut props: Vec<(u16, [u8; 3])> = Vec::new();

    if has_font {
        flags1 |= FLAG_FONT;
        let mut fb = [0u8; DXF_FONT_LEN];
        fb[64..68].copy_from_slice(&(-1i32).to_le_bytes()); // dyHeight = unchanged
        let style_mod = dxf.bold || dxf.italic;
        let grbit: u32 = if dxf.italic { 0x02 } else { 0 };
        let bls: u16 = if dxf.bold {
            700
        } else if dxf.italic {
            400
        } else {
            0
        };
        fb[68..72].copy_from_slice(&grbit.to_le_bytes());
        fb[72..74].copy_from_slice(&bls.to_le_bytes());
        let icv: i32 = if let Some(rgb) = dxf.color {
            props.push((XFPROP_FONT_COLOR, rgb));
            i32::from(palette_idx(rgb))
        } else {
            -1
        };
        fb[80..84].copy_from_slice(&icv.to_le_bytes());
        let grbit_mod: u32 = if style_mod { 0x0000_0098 } else { 0x0000_009A };
        fb[88..92].copy_from_slice(&grbit_mod.to_le_bytes());
        fb[92..96].copy_from_slice(&1u32.to_le_bytes()); // sss_mod = unchanged
        fb[96..100].copy_from_slice(&1u32.to_le_bytes()); // uls_mod = unchanged
        fb[116..118].copy_from_slice(&1u16.to_le_bytes()); // wReserved = 1
        blocks.extend_from_slice(&fb);
    }

    if has_bord {
        flags1 |= FLAG_BORD;
        let side_flags = [
            FLAG_BORD_LEFT_UNUSED,
            FLAG_BORD_RIGHT_UNUSED,
            FLAG_BORD_TOP_UNUSED,
            FLAG_BORD_BOT_UNUSED,
        ];
        let side_props = [
            XFPROP_BORD_LEFT,
            XFPROP_BORD_RIGHT,
            XFPROP_BORD_TOP,
            XFPROP_BORD_BOT,
        ];
        let mut w0 = 0u16;
        let mut w1 = 0u16;
        let mut d2 = 0u32;
        for (s, entry) in parsed_borders.into_iter().enumerate() {
            if let Some((code, rgb)) = entry {
                flags1 &= !side_flags[s];
                w0 |= u16::from(code) << (s * 4);
                let icv = u32::from(palette_idx(rgb)) & 0x7F;
                match s {
                    0 => w1 |= icv as u16,
                    1 => w1 |= (icv as u16) << 7,
                    2 => d2 |= icv,
                    3 => d2 |= icv << 7,
                    _ => unreachable!(),
                }
                props.push((side_props[s], rgb));
            }
        }
        blocks.extend_from_slice(&w0.to_le_bytes());
        blocks.extend_from_slice(&w1.to_le_bytes());
        blocks.extend_from_slice(&d2.to_le_bytes());
    }

    if has_patt {
        let rgb = dxf.fill.unwrap();
        flags1 |= FLAG_PATT;
        flags1 &= !(FLAG_PATT_STYLE_UNUSED | FLAG_PATT_BG_UNUSED);
        let w0: u16 = 1u16 << 10; // fls = 1 (solid)
        let icv_bg = u16::from(palette_idx(rgb)) & 0x7F;
        let w1: u16 = ICV_AUTO_FG | (icv_bg << 7);
        blocks.extend_from_slice(&w0.to_le_bytes());
        blocks.extend_from_slice(&w1.to_le_bytes());
        props.push((XFPROP_FILL_BG, rgb));
    }

    let mut dxfn = Vec::with_capacity(6 + blocks.len());
    dxfn.extend_from_slice(&flags1.to_le_bytes());
    dxfn.extend_from_slice(&flags2.to_le_bytes());
    dxfn.extend_from_slice(&blocks);
    Ok((dxfn, props, true))
}

fn encode_cfex_record(
    bbox: (u32, u32, u32, u32),
    nid: u16,
    icf: u16,
    cp: u8,
    template: u8,
    priority: u16,
    stop: bool,
    has_dxf: bool,
    dxfn: &[u8],
    props: &[(u16, [u8; 3])],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + dxfn.len() + props.len() * 20);
    // FrtRefHeaderU (12B)
    out.extend_from_slice(&CFEX.to_le_bytes());
    out.extend_from_slice(&0x0001u16.to_le_bytes());
    push_ref8u(&mut out, bbox);
    // fIsCF12 = 0 (4B)
    out.extend_from_slice(&0u32.to_le_bytes());
    // CFExNonCF12 fixed (10B)
    out.extend_from_slice(&nid.to_le_bytes());
    out.extend_from_slice(&icf.to_le_bytes());
    out.push(cp);
    out.push(template);
    out.extend_from_slice(&priority.to_le_bytes());
    out.push(0x01 | if stop { 0x02 } else { 0x00 });
    if has_dxf {
        out.push(1);
        let xfprops_len = if props.is_empty() {
            0
        } else {
            8 + props.len() * 20
        };
        let cb_dxf = (dxfn.len() + xfprops_len) as u32;
        out.extend_from_slice(&cb_dxf.to_le_bytes());
        out.extend_from_slice(dxfn);
        if !props.is_empty() {
            out.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF, 0x00, 0x00]);
            out.extend_from_slice(&(props.len() as u16).to_le_bytes());
            for &(prop_type, rgb) in props {
                out.extend_from_slice(&prop_type.to_le_bytes());
                out.extend_from_slice(&20u16.to_le_bytes()); // cb = 20
                out.extend_from_slice(&2u16.to_le_bytes()); // xclrType = RGB
                out.extend_from_slice(&0u16.to_le_bytes()); // tint = 0
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 0xFF]);
                out.extend_from_slice(&[0u8; 8]);
            }
        }
    } else {
        out.push(0);
    }
    // TemplateParm: cbTemplateParm = 16 + 16 zero bytes
    out.push(16);
    out.extend_from_slice(&[0u8; 16]);
    out
}

struct EncodedCfRule {
    cf_body: Vec<u8>,
    cp: u8,
    template: u8,
    priority: u16,
    stop: bool,
    has_dxf: bool,
    dxfn: Vec<u8>,
    props: Vec<(u16, [u8; 3])>,
}

fn cfex_encoded_len(has_dxf: bool, dxfn_len: usize, props_len: usize) -> usize {
    // FrtRefHeaderU(12) + fIsCF12(4) + CFExNonCF12 fixed(10) + bHasDxf(1) + TemplateParm(17)
    let base = 12 + 4 + 10 + 1 + 17;
    if !has_dxf {
        return base;
    }
    let xfprops_len = if props_len == 0 { 0 } else { 8 + props_len * 20 };
    base + 4 + dxfn_len + xfprops_len
}

fn encode_single_cf_rule(
    sheet: &Sheet,
    rule: &CfRule,
    anchor: (u32, u32),
    priority_u32: u32,
    compiler: &mut Compiler<'_>,
    palette_idx: &mut dyn FnMut([u8; 3]) -> u8,
) -> Result<EncodedCfRule> {
    let priority = u16::try_from(priority_u32)
        .map_err(|_| anyhow!("条件格式优先级超出 .xls u16 上限"))?;
    let (ct, cp, template, f1, f2, dxf_idx) = match &rule.kind {
        CfKind::CellIs { op, a, b, dxf } => {
            let f1 = compile_cf_formula(a, anchor, compiler)?;
            let f2 = if op_needs_pair(*op) {
                compile_cf_formula(b, anchor, compiler)?
            } else {
                Vec::new()
            };
            (1u8, op_to_cp(*op), 0u8, f1, f2, *dxf)
        }
        CfKind::Expr { formula, dxf } => {
            let f1 = compile_cf_formula(formula, anchor, compiler)?;
            (2u8, 0u8, 1u8, f1, Vec::new(), *dxf)
        }
        _ => bail!(
            "工作表 {} 含旧版 .xls 不支持的条件格式规则类型",
            sheet.name
        ),
    };
    let empty_dxf = Dxf::default();
    let dxf = if dxf_idx == usize::MAX {
        &empty_dxf
    } else {
        sheet
            .cf
            .dxfs
            .get(dxf_idx)
            .ok_or_else(|| anyhow!("条件格式 dxfId={dxf_idx} 越界"))?
    };
    let (dxfn, props, has_dxf) = encode_dxfn(dxf, palette_idx)?;

    let mut cf_body = Vec::with_capacity(6 + dxfn.len() + f1.len() + f2.len());
    cf_body.push(ct);
    cf_body.push(cp);
    cf_body.extend_from_slice(&(f1.len() as u16).to_le_bytes());
    cf_body.extend_from_slice(&(f2.len() as u16).to_le_bytes());
    cf_body.extend_from_slice(&dxfn);
    cf_body.extend_from_slice(&f1);
    cf_body.extend_from_slice(&f2);
    ensure!(
        cf_body.len() <= MAX_BIFF_BODY,
        "工作表 {} 单条条件格式记录超过 8224 字节上限",
        sheet.name
    );
    ensure!(
        cfex_encoded_len(has_dxf, dxfn.len(), props.len()) <= MAX_BIFF_BODY,
        "工作表 {} 条件格式扩展记录超过 8224 字节上限",
        sheet.name
    );

    Ok(EncodedCfRule {
        cf_body,
        cp,
        template,
        priority,
        stop: rule.stop,
        has_dxf,
        dxfn,
        props,
    })
}

fn encode_sheet_cf_inner(
    sheet: &Sheet,
    compiler: &mut Compiler<'_>,
    palette_idx: &mut dyn FnMut([u8; 3]) -> u8,
    emit: &mut dyn FnMut(u16, &[u8]),
    allow_partial: bool,
) -> Result<()> {
    let cf = &sheet.cf;
    if !allow_partial {
        ensure!(
            !cf.unknown_ext && !cf.dxf_unsupported,
            "工作表 {} 含未建模的扩展条件格式，无法无损写入 .xls",
            sheet.name
        );
    }
    if cf.blocks.is_empty() {
        return Ok(());
    }

    let mut cfex_records: Vec<Vec<u8>> = Vec::new();
    let mut seq_priority: u32 = 1;
    let mut next_nid: usize = 1;

    'blocks: for block in &cf.blocks {
        if block.pivot {
            if allow_partial {
                continue;
            }
            bail!("工作表 {} 含透视表作用域条件格式，无法写入 .xls", sheet.name);
        }
        if block.rules.is_empty() {
            continue;
        }
        if block.ranges.is_empty() {
            if allow_partial {
                continue;
            }
            bail!("工作表 {} 条件格式块缺少有效区域", sheet.name);
        }
        if block.ranges.len() > MAX_RANGES_PER_CONDFMT {
            if allow_partial {
                continue;
            }
            bail!("工作表 {} 条件格式区域数量超出 .xls 单记录上限", sheet.name);
        }

        let norm_ranges: Vec<(u32, u32, u32, u32)> = match block
            .ranges
            .iter()
            .copied()
            .map(biff8_range)
            .collect::<Result<Vec<_>>>()
        {
            Ok(r) => r,
            Err(e) => {
                if allow_partial {
                    continue;
                }
                return Err(e);
            }
        };

        let mut min_r = u32::MAX;
        let mut min_c = u32::MAX;
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        for &(r1, c1, r2, c2) in &norm_ranges {
            min_r = min_r.min(r1);
            min_c = min_c.min(c1);
            max_r = max_r.max(r2);
            max_c = max_c.max(c2);
        }
        let bbox = (min_r, min_c, max_r, max_c);
        let anchor = (norm_ranges[0].0, norm_ranges[0].1);

        let mut encoded_rules: Vec<EncodedCfRule> = Vec::with_capacity(block.rules.len());
        for rule in &block.rules {
            let pri_u32 = if rule.priority > 0 {
                rule.priority
            } else {
                seq_priority
            };
            seq_priority = seq_priority.saturating_add(1);

            match encode_single_cf_rule(sheet, rule, anchor, pri_u32, compiler, palette_idx) {
                Ok(enc) => encoded_rules.push(enc),
                Err(e) => {
                    if allow_partial {
                        continue;
                    }
                    return Err(e);
                }
            }
        }

        if encoded_rules.is_empty() {
            continue;
        }

        // Enforce MS-XLS §2.4.58: every emitted `CONDFMT` record has `1 <= ccf <= 3`.
        // Blocks with >3 classic rules are split across multiple `CONDFMT` records with
        // distinct `nid` and matching `CFEx` priorities/stop flags/RGB properties.
        for chunk in encoded_rules.chunks(MAX_CF_RULES_PER_CONDFMT) {
            if next_nid > MAX_CONDFMT_BLOCKS {
                if allow_partial {
                    break 'blocks;
                }
                bail!("工作表 {} 条件格式块数量超出 .xls 上限", sheet.name);
            }
            let nid = next_nid as u16;
            next_nid += 1;

            let mut condfmt = Vec::with_capacity(14 + norm_ranges.len() * 8);
            condfmt.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            let flags = (nid << 1) | 0x0001; // fNeedRecalc = 1
            condfmt.extend_from_slice(&flags.to_le_bytes());
            push_ref8u(&mut condfmt, bbox);
            condfmt.extend_from_slice(&(norm_ranges.len() as u16).to_le_bytes());
            for &rect in &norm_ranges {
                push_ref8u(&mut condfmt, rect);
            }
            ensure!(
                condfmt.len() <= MAX_BIFF_BODY,
                "工作表 {} CONDFMT 记录超过 8224 字节上限",
                sheet.name
            );

            let mut chunk_cfex: Vec<Vec<u8>> = Vec::with_capacity(chunk.len());
            for (icf, rule) in chunk.iter().enumerate() {
                let cfex = encode_cfex_record(
                    bbox,
                    nid,
                    icf as u16,
                    rule.cp,
                    rule.template,
                    rule.priority,
                    rule.stop,
                    rule.has_dxf,
                    &rule.dxfn,
                    &rule.props,
                );
                ensure!(
                    cfex.len() <= MAX_BIFF_BODY,
                    "工作表 {} 条件格式扩展记录超过 8224 字节上限",
                    sheet.name
                );
                chunk_cfex.push(cfex);
            }

            emit(CONDFMT, &condfmt);
            for rule in chunk {
                emit(CF, &rule.cf_body);
            }
            cfex_records.extend(chunk_cfex);
        }
    }

    for cfex in &cfex_records {
        emit(CFEX, cfex);
    }
    Ok(())
}

/// 将单张工作表的条件格式严格编码为 BIFF8 `CONDFMT (0x01B0)` + `CF (0x01B1)` + `CFEx (0x087B)` 记录流。
/// 遇到任何未建模规则或扩展属性时返回错误。
pub(crate) fn encode_sheet_cf(
    sheet: &Sheet,
    compiler: &mut Compiler<'_>,
    palette_idx: &mut dyn FnMut([u8; 3]) -> u8,
    emit: &mut dyn FnMut(u16, &[u8]),
) -> Result<()> {
    encode_sheet_cf_inner(sheet, compiler, palette_idx, emit, false)
}

/// 逐块/逐规则写出工作表中所有可无损表示的经典条件格式（`CellIs` / `Expr`），
/// 仅跳过不支持的规则或块（如色阶/数据条/图标集/透视作用域/超限区域），
/// 避免单张工作表中的扩展条件格式拖累其他经典规则或其他工作表的条件格式。
pub(crate) fn encode_sheet_cf_supported(
    sheet: &Sheet,
    compiler: &mut Compiler<'_>,
    palette_idx: &mut dyn FnMut([u8; 3]) -> u8,
    emit: &mut dyn FnMut(u16, &[u8]),
) -> Result<()> {
    encode_sheet_cf_inner(sheet, compiler, palette_idx, emit, true)
}

/// 返回工作簿中存在无法完整写入旧版 `.xls` 条件格式的工作表名称列表。
pub(crate) fn degraded_sheets(wb: &Workbook) -> Vec<String> {
    inspect_rules(wb, &mut |_| 8, false)
}

pub(crate) fn visit_palette(wb: &Workbook, palette: &mut dyn FnMut([u8; 3]) -> u8) {
    inspect_rules(wb, palette, true);
}

fn inspect_rules(wb: &Workbook, palette: &mut dyn FnMut([u8; 3]) -> u8, supported_only: bool) -> Vec<String> {
    if wb
        .sheets
        .iter()
        .all(|s| s.cf.blocks.is_empty() && !s.cf.unknown_ext && !s.cf.dxf_unsupported)
    {
        return Vec::new();
    }
    let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let mut names = NameSpace::default();
    for (name, scope, _) in &wb.names {
        names.push_user(name.clone(), *scope);
    }
    let mut externs = Externs::default();
    let mut dummy_emit = |_tag: u16, _body: &[u8]| {};

    let mut degraded = Vec::new();
    for (cur_sheet, sheet) in wb.sheets.iter().enumerate() {
        let mut compiler = Compiler {
            sheets: &sheet_names,
            cur_sheet,
            externs: &mut externs,
            names: &mut names,
            books: &[],
            extra: Vec::new(),
        };
        if encode_sheet_cf_inner(sheet, &mut compiler, palette, &mut dummy_emit, supported_only).is_err() {
            degraded.push(sheet.name.clone());
        }
    }
    degraded
}

/// 判断整本工作簿的所有条件格式能否由原生 BIFF8 写入器无损保存。
#[allow(dead_code)]
pub(crate) fn can_write(wb: &Workbook) -> bool {
    degraded_sheets(wb).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cf::{Cfvo, CfvoKind, TextOp, TimePeriod};
    use crate::xls_formula::{
        DecodedSupBook, parse_externname, parse_externsheet, parse_name_record, parse_supbook,
    };
    use std::io::Read;
    use std::path::Path;

    fn read_workbook_stream(rel: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let mut cf = cfb::open(&path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
        let mut buf = Vec::new();
        let name = if cf.is_stream("/Workbook") {
            "/Workbook"
        } else {
            "/Book"
        };
        cf.open_stream(name)
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        buf
    }

    /// 极简 Globals 解析：抽取调色板、`DecodeContext` 与各工作表子流切片。
    fn extract_sheets(stream: &[u8]) -> ([[u8; 3]; 64], DecodeContext, Vec<(String, &[u8])>) {
        let mut palette = crate::xls_style::DEFAULT_PALETTE;
        let mut ctx = DecodeContext::default();
        let mut slots: Vec<(usize, String, bool)> = Vec::new();
        let mut pos = 0usize;
        while pos + 4 <= stream.len() {
            let tag = u16le(stream, pos).unwrap();
            let len = usize::from(u16le(stream, pos + 2).unwrap());
            let body = &stream[pos + 4..pos + 4 + len];
            pos += 4 + len;
            match tag {
                0x0092 if body.len() >= 2 => {
                    let ccv = usize::from(u16le(body, 0).unwrap());
                    for k in 0..ccv {
                        let off = 2 + k * 4;
                        if off + 3 <= body.len() && 8 + k < 64 {
                            palette[8 + k] = [body[off], body[off + 1], body[off + 2]];
                        }
                    }
                }
                0x0085 if body.len() >= 8 => {
                    let bof = u32le(body, 0).unwrap() as usize;
                    let is_ws = body[5] == 0;
                    let cch = usize::from(body[6]);
                    let flags = body[7];
                    let raw = &body[8..8 + cch * if flags & 1 != 0 { 2 } else { 1 }];
                    let name = if flags & 1 != 0 {
                        let u: Vec<u16> = raw
                            .chunks_exact(2)
                            .map(|c| u16::from_le_bytes([c[0], c[1]]))
                            .collect();
                        String::from_utf16_lossy(&u)
                    } else {
                        raw.iter().map(|&b| char::from(b)).collect()
                    };
                    ctx.sheets.push(name.clone());
                    slots.push((bof, name, is_ws));
                }
                0x01AE => {
                    ctx.supbooks.push(parse_supbook(body));
                    ctx.extern_names.push(Vec::new());
                }
                0x0023 => {
                    if let Some(list) = ctx.extern_names.last_mut() {
                        list.push(parse_externname(body).unwrap_or_default());
                    }
                }
                0x0017 => parse_externsheet(body, &mut ctx.extern_sheets),
                0x0018 => {
                    ctx.names.push(parse_name_record(body).unwrap_or(crate::xls_formula::DecodedName {
                        name: String::new(),
                        is_builtin: false,
                        scope_sheet: 0,
                    }));
                }
                EOF => break,
                _ => {}
            }
        }
        slots.sort_by_key(|s| s.0);
        let mut out = Vec::new();
        for idx in 0..slots.len() {
            let (start, ref name, is_ws) = slots[idx];
            if !is_ws {
                continue;
            }
            let end = slots.get(idx + 1).map_or(stream.len(), |s| s.0);
            out.push((name.clone(), &stream[start..end]));
        }
        (palette, ctx, out)
    }

    fn roundtrip_sheet(sheet: &Sheet, names_list: &[(&str, Option<usize>)]) -> (CfSheet, Vec<(u16, Vec<u8>)>) {
        let mut palette = crate::xls_style::DEFAULT_PALETTE;
        let mut used = [false; 64];
        let mut alloc_color = |rgb: [u8; 3]| -> u8 {
            let slot = (8..64)
                .find(|&i| palette[i] == rgb)
                .or_else(|| (8..64).rev().find(|&i| !used[i]))
                .unwrap_or(8);
            if !used[slot] {
                palette[slot] = rgb;
            }
            used[slot] = true;
            slot as u8
        };

        let sheet_names = vec![sheet.name.clone()];
        let mut externs = Externs::default();
        let mut ns = NameSpace::default();
        for &(n, sc) in names_list {
            ns.push_user(n.to_owned(), sc);
        }
        let mut compiler = Compiler {
            sheets: &sheet_names,
            cur_sheet: 0,
            externs: &mut externs,
            names: &mut ns,
            books: &[],
            extra: Vec::new(),
        };

        let mut recs: Vec<(u16, Vec<u8>)> = Vec::new();
        encode_sheet_cf(sheet, &mut compiler, &mut alloc_color, &mut |tag, body| {
            recs.push((tag, body.to_vec()));
        })
        .expect("encode_sheet_cf");

        // 构造带 BOF/EOF 的工作表子流并校验每条记录的 is_modeled_cf_record 与 formula_tokens
        let mut stream = Vec::new();
        stream.extend_from_slice(&BOF.to_le_bytes());
        stream.extend_from_slice(&4u16.to_le_bytes());
        stream.extend_from_slice(&[0x00, 0x06, 0x10, 0x00]);
        for (tag, body) in &recs {
            assert!(
                is_modeled_cf_record(*tag, body),
                "encoded record 0x{tag:04X} must pass is_modeled_cf_record"
            );
            assert!(
                formula_tokens(*tag, body).is_some(),
                "encoded record 0x{tag:04X} must return Some from formula_tokens"
            );
            stream.extend_from_slice(&tag.to_le_bytes());
            stream.extend_from_slice(&(body.len() as u16).to_le_bytes());
            stream.extend_from_slice(body);
        }
        stream.extend_from_slice(&EOF.to_le_bytes());
        stream.extend_from_slice(&0u16.to_le_bytes());

        let mut ctx = DecodeContext::default();
        ctx.sheets = sheet_names;
        ctx.supbooks.push(DecodedSupBook::SelfBook);
        for (name, scope, _) in &ns.user {
            ctx.names.push(crate::xls_formula::DecodedName {
                name: name.clone(),
                is_builtin: false,
                scope_sheet: scope.map_or(0, |s| (s + 1) as u16),
            });
        }
        let (decoded, all_modeled) = decode_sheet_cf(&stream, &palette, &[], &ctx);
        assert!(all_modeled, "encoded CF stream must decode with all_modeled=true");
        (decoded, recs)
    }

    #[test]
    fn decodes_real_wps_recon_attendance_fixture() {
        let stream = read_workbook_stream("tests/fixtures/xls-m0/wps_recon_attendance.xls");
        let (palette, ctx, sheets) = extract_sheets(&stream);
        assert_eq!(sheets.len(), 4);

        // Sheet 0: 对账单 (3 CF rules)
        let (s0_cf, s0_ok) = decode_sheet_cf(sheets[0].1, &palette, &[], &ctx);
        assert!(s0_ok, "对账单 CF must be 100% modeled");
        assert!(!s0_cf.unknown_ext);
        assert_eq!(s0_cf.blocks.len(), 3);

        // Rule 1: E5:E22 CellIs > 5000, bold + #C00000 font + #FFD8D8 fill
        assert_eq!(s0_cf.blocks[0].ranges, vec![(4, 4, 21, 4)]);
        assert_eq!(s0_cf.blocks[0].rules.len(), 1);
        assert_eq!(s0_cf.blocks[0].rules[0].priority, 1);
        assert!(!s0_cf.blocks[0].rules[0].stop);
        match &s0_cf.blocks[0].rules[0].kind {
            CfKind::CellIs { op, a, b, dxf } => {
                assert_eq!(*op, CfOp::Greater);
                assert_eq!(a, "5000");
                assert!(b.is_empty());
                let d = &s0_cf.dxfs[*dxf];
                assert!(d.bold);
                assert!(!d.italic);
                assert_eq!(d.color, Some([0xC0, 0x00, 0x00]));
                assert_eq!(d.fill, Some([0xFF, 0xD8, 0xD8]));
            }
            other => panic!("unexpected rule 0: {other:?}"),
        }

        // Rule 2: F5:F22 CellIs < 0, #C05000 font + #FFFFCC fill
        assert_eq!(s0_cf.blocks[1].ranges, vec![(4, 5, 21, 5)]);
        assert_eq!(s0_cf.blocks[1].rules[0].priority, 2);
        match &s0_cf.blocks[1].rules[0].kind {
            CfKind::CellIs { op, a, dxf, .. } => {
                assert_eq!(*op, CfOp::Less);
                assert_eq!(a, "0");
                let d = &s0_cf.dxfs[*dxf];
                assert!(!d.bold);
                assert_eq!(d.color, Some([0xC0, 0x50, 0x00]));
                assert_eq!(d.fill, Some([0xFF, 0xFF, 0xCC]));
            }
            other => panic!("unexpected rule 1: {other:?}"),
        }

        // Rule 3: A5:H22 Expr ($G9="异常" per WPS ActiveCell=A1 binary encoding), #FFE0E0 fill
        assert_eq!(s0_cf.blocks[2].ranges, vec![(4, 0, 21, 7)]);
        assert_eq!(s0_cf.blocks[2].rules[0].priority, 3);
        match &s0_cf.blocks[2].rules[0].kind {
            CfKind::Expr { formula, dxf } => {
                assert_eq!(formula, "$G9=\"异常\"");
                let d = &s0_cf.dxfs[*dxf];
                assert_eq!(d.fill, Some([0xFF, 0xE0, 0xE0]));
                assert!(d.color.is_none());
            }
            other => panic!("unexpected rule 2: {other:?}"),
        }

        // Sheet 1: 考勤表 (1 CF rule on D4:H11)
        let (s1_cf, s1_ok) = decode_sheet_cf(sheets[1].1, &palette, &[], &ctx);
        assert!(s1_ok, "考勤表 CF must be 100% modeled");
        assert_eq!(s1_cf.blocks.len(), 1);
        assert_eq!(s1_cf.blocks[0].ranges, vec![(3, 3, 10, 7)]);
        match &s1_cf.blocks[0].rules[0].kind {
            CfKind::CellIs { op, a, dxf, .. } => {
                assert_eq!(*op, CfOp::Equal);
                assert_eq!(a, "\"\"\"缺勤\"\"\"");
                let d = &s1_cf.dxfs[*dxf];
                assert!(d.bold);
                assert_eq!(d.color, Some([0xFF, 0x00, 0x00]));
                assert_eq!(d.fill, Some([0xFF, 0xCC, 0xCC]));
            }
            other => panic!("unexpected 考勤表 rule: {other:?}"),
        }

        // Roundtrip decoded 对账单 CF through encode_sheet_cf -> decode_sheet_cf
        let mut sh = Sheet::new("对账单");
        sh.cf = s0_cf.clone();
        let (rt, _) = roundtrip_sheet(&sh, &[]);
        assert_eq!(rt, s0_cf);
    }

    #[test]
    fn decodes_features_xls_and_flags_cf12_color_scale_unmodeled() {
        let stream = read_workbook_stream("tests/fixtures/qa01/formats/features.xls");
        let (palette, ctx, sheets) = extract_sheets(&stream);
        let (cf, ok) = decode_sheet_cf(sheets[0].1, &palette, &[], &ctx);
        assert!(!ok, "features.xls contains CF12 ColorScale so all_modeled must be false");
        assert!(cf.unknown_ext, "CF12 must set unknown_ext=true");
        assert_eq!(cf.blocks.len(), 1);
        assert_eq!(cf.blocks[0].ranges, vec![(1, 1, 4, 1)]);
        match &cf.blocks[0].rules[0].kind {
            CfKind::CellIs { op, a, dxf, .. } => {
                assert_eq!(*op, CfOp::Greater);
                assert_eq!(a, "20");
                assert_eq!(cf.dxfs[*dxf].fill, Some([0xFF, 0xC7, 0xCE]));
            }
            other => panic!("unexpected rule: {other:?}"),
        }
    }

    #[test]
    fn decodes_metadata_xls_empty_dxf_with_stop_if_true() {
        let stream = read_workbook_stream("tests/fixtures/office-compat/metadata.xls");
        let (palette, ctx, sheets) = extract_sheets(&stream);
        let (cf, ok) = decode_sheet_cf(sheets[0].1, &palette, &[], &ctx);
        assert!(ok, "metadata.xls CF must be modeled");
        assert_eq!(cf.blocks.len(), 1);
        assert_eq!(cf.blocks[0].ranges, vec![(1, 0, 2, 0)]);
        assert!(cf.blocks[0].rules[0].stop);
        assert_eq!(cf.blocks[0].rules[0].priority, 1);
        match &cf.blocks[0].rules[0].kind {
            CfKind::CellIs { op, a, dxf, .. } => {
                assert_eq!(*op, CfOp::Greater);
                assert_eq!(a, "4");
                assert_eq!(cf.dxfs[*dxf], Dxf::default());
            }
            other => panic!("unexpected rule: {other:?}"),
        }
    }

    #[test]
    fn roundtrips_all_8_cell_is_ops_expr_relative_refs_multi_range_and_full_dxf() {
        let mut sh = Sheet::new("CFAll");
        let all_ops = [
            (CfOp::Between, "10", "20"),
            (CfOp::NotBetween, "-5.5", "100.25"),
            (CfOp::Equal, "\"异常\"", ""),
            (CfOp::NotEqual, "0", ""),
            (CfOp::Greater, "$A$1", ""),
            (CfOp::Less, "B5*2", ""),
            (CfOp::GreaterEq, "100", ""),
            (CfOp::LessEq, "999.5", ""),
        ];
        for (i, (op, a, b)) in all_ops.iter().enumerate() {
            let dxf_idx = sh.cf.dxfs.len();
            sh.cf.dxfs.push(Dxf {
                bold: i % 2 == 0,
                italic: i % 3 == 0,
                color: Some([20 + (i as u8) * 20, 40, 180]),
                fill: Some([255, 220 - (i as u8) * 10, 180]),
                border: if i == 0 {
                    Some(DxfBorder {
                        sides: [
                            Some(("thin".into(), [0, 128, 0])),
                            Some(("dashed".into(), [128, 0, 128])),
                            Some(("dotted".into(), [0, 0, 255])),
                            Some(("dashDot".into(), [128, 0, 0])),
                        ],
                    })
                } else {
                    None
                },
                ..Default::default()
            });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(4, 1, 20, 3)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: *op,
                        a: (*a).into(),
                        b: (*b).into(),
                        dxf: dxf_idx,
                    },
                    stop: i % 2 == 1,
                    priority: (i + 1) as u32,
                }],
                pivot: false,
            });
        }

        // Expr rule with exact Excel/WPS byte parity check: A5:H22 with =$G5="异常"
        let expr_dxf = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            bold: true,
            italic: true,
            color: Some([255, 0, 0]),
            fill: Some([255, 255, 204]),
            border: Some(DxfBorder {
                sides: [
                    Some(("medium".into(), [10, 20, 30])),
                    Some(("double".into(), [40, 50, 60])),
                    Some(("hair".into(), [70, 80, 90])),
                    Some(("slantDashDot".into(), [100, 110, 120])),
                ],
            }),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(4, 0, 21, 7)],
            rules: vec![CfRule {
                kind: CfKind::Expr {
                    formula: "$G5=\"异常\"".into(),
                    dxf: expr_dxf,
                },
                stop: true,
                priority: 9,
            }],
            pivot: false,
        });

        // Multi-range block (including out-of-order range where ranges[0] is below/right of ranges[1])
        let multi_dxf = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            italic: true,
            fill: Some([12, 34, 56]),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(5, 2, 10, 2), (1, 0, 3, 0)],
            rules: vec![CfRule {
                kind: CfKind::Expr {
                    formula: "SUM($A6:C6)>10".into(),
                    dxf: multi_dxf,
                },
                stop: false,
                priority: 10,
            }],
            pivot: false,
        });

        let (decoded, recs) = roundtrip_sheet(&sh, &[]);
        assert_eq!(decoded, sh.cf);

        // Verify byte-exact formula tokens for A5:H22 Expr `$G5="异常"` match WPS 12.0 & Excel 16.0!
        let expr_cf_body = recs
            .iter()
            .filter(|(t, _)| *t == CF)
            .nth(8)
            .map(|(_, b)| b.as_slice())
            .unwrap();
        let toks = formula_tokens(CF, expr_cf_body).unwrap();
        assert_eq!(
            toks,
            vec![&[0x4c, 0x00, 0x00, 0x06, 0x80, 0x17, 0x02, 0x01, 0x02, 0x5f, 0x38, 0x5e, 0x0b][..]]
        );
    }

    #[test]
    fn can_write_rejects_all_unmodeled_cf_variants_and_dxf_attrs() {
        let make_wb = |cf: CfSheet| -> Workbook {
            let mut wb = Workbook::new_blank();
            wb.sheets[0].cf = cf;
            wb
        };

        // Empty workbook is writable
        assert!(can_write(&Workbook::new_blank()));

        // Valid CellIs + Expr is writable
        assert!(can_write(&make_wb(CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 10, 2)],
                rules: vec![
                    CfRule {
                        kind: CfKind::CellIs {
                            op: CfOp::Greater,
                            a: "100".into(),
                            b: String::new(),
                            dxf: 0,
                        },
                        stop: false,
                        priority: 1,
                    },
                    CfRule {
                        kind: CfKind::Expr {
                            formula: "=$A1>0".into(),
                            dxf: 0,
                        },
                        stop: true,
                        priority: 2,
                    },
                ],
                pivot: false,
            }],
            dxfs: vec![Dxf {
                bold: true,
                fill: Some([255, 230, 230]),
                ..Default::default()
            }],
            unknown_ext: false,
            dxf_unsupported: false,
        })));

        // Unsupported CfKind variants
        let unsupported_kinds: Vec<CfKind> = vec![
            CfKind::Text { contains: "abc".into(), dxf: 0 },
            CfKind::TextMatch { op: TextOp::BeginsWith, text: "x".into(), dxf: 0 },
            CfKind::TimePeriod { period: TimePeriod::Today, dxf: 0 },
            CfKind::Blanks { blank: true, dxf: 0 },
            CfKind::Errors { error: true, dxf: 0 },
            CfKind::Dup { unique: false, dxf: 0 },
            CfKind::Top { top: true, n: 10, percent: false, dxf: 0 },
            CfKind::Avg { above: true, equal: false, std_dev: 0, dxf: 0 },
            CfKind::Scale {
                points: vec![(Cfvo::min(), [255, 0, 0]), (Cfvo::max(), [0, 255, 0])],
            },
            CfKind::Bar {
                color: [99, 142, 198],
                neg_color: None,
                min: Cfvo::min(),
                max: Cfvo::max(),
                show_value: true,
            },
            CfKind::IconSet {
                set: "3Arrows".into(),
                reverse: false,
                thresholds: vec![
                    Cfvo::new(CfvoKind::Percent, 0.0),
                    Cfvo::new(CfvoKind::Percent, 33.0),
                    Cfvo::new(CfvoKind::Percent, 67.0),
                ],
                show_value: true,
            },
        ];
        for kind in unsupported_kinds {
            let wb = make_wb(CfSheet {
                blocks: vec![CfBlock {
                    ranges: vec![(0, 0, 5, 0)],
                    rules: vec![CfRule { kind, stop: false, priority: 1 }],
                    pivot: false,
                }],
                dxfs: vec![Dxf::default()],
                unknown_ext: false,
                dxf_unsupported: false,
            });
            assert!(!can_write(&wb), "unsupported CfKind must make can_write false");
        }

        // unknown_ext / dxf_unsupported / pivot
        assert!(!can_write(&make_wb(CfSheet { unknown_ext: true, ..Default::default() })));
        assert!(!can_write(&make_wb(CfSheet { dxf_unsupported: true, ..Default::default() })));
        assert!(!can_write(&make_wb(CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 5, 0)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs { op: CfOp::Greater, a: "1".into(), b: String::new(), dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: true,
            }],
            dxfs: vec![Dxf::default()],
            ..Default::default()
        })));

        // Unsupported Dxf attributes: font name, num_fmt, unknown border style
        for bad_dxf in [
            Dxf { font: Some("Arial".into()), ..Default::default() },
            Dxf { num_fmt: Some("0.00%".into()), ..Default::default() },
            Dxf {
                border: Some(DxfBorder {
                    sides: [Some(("mysteryBorder".into(), [0, 0, 0])), None, None, None],
                }),
                ..Default::default()
            },
        ] {
            let wb = make_wb(CfSheet {
                blocks: vec![CfBlock {
                    ranges: vec![(0, 0, 5, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::CellIs { op: CfOp::Equal, a: "1".into(), b: String::new(), dxf: 0 },
                        stop: false,
                        priority: 1,
                    }],
                    pivot: false,
                }],
                dxfs: vec![bad_dxf],
                ..Default::default()
            });
            assert!(!can_write(&wb), "unsupported Dxf attr must make can_write false");
        }

        // Out-of-bounds BIFF8 coordinates & array constant formula
        assert!(!can_write(&make_wb(CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 70_000, 0)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs { op: CfOp::Greater, a: "1".into(), b: String::new(), dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            }],
            dxfs: vec![Dxf::default()],
            ..Default::default()
        })));
        assert!(!can_write(&make_wb(CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 5, 0)],
                rules: vec![CfRule {
                    kind: CfKind::Expr { formula: "SUM({1,2})>0".into(), dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            }],
            dxfs: vec![Dxf::default()],
            ..Default::default()
        })));
    }

    #[test]
    fn is_modeled_cf_record_rejects_unmodeled_flags_and_cf12_records() {
        assert!(!is_modeled_cf_record(CONDFMT12, &[0; 24]));
        assert!(!is_modeled_cf_record(CF12, &[0; 24]));

        // CFEx with fIsCF12 = 1 -> false
        let mut cfex_cf12 = vec![0u8; 18];
        cfex_cf12[0..2].copy_from_slice(&CFEX.to_le_bytes());
        cfex_cf12[12..16].copy_from_slice(&1u32.to_le_bytes());
        assert!(!is_modeled_cf_record(CFEX, &cfex_cf12));
        assert!(formula_tokens(CFEX, &cfex_cf12).is_none());

        // CFEx with iTemplate = 2 (e.g. ContainsText template) -> false
        let mut cfex_tpl = vec![0u8; 43];
        cfex_tpl[0..2].copy_from_slice(&CFEX.to_le_bytes());
        cfex_tpl[21] = 2; // iTemplate=2
        cfex_tpl[26] = 16; // cbTemplateParm=16
        assert!(!is_modeled_cf_record(CFEX, &cfex_tpl));

        // CF with fAlign=1 (8B) -> unmodeled, but formula_tokens still extracts f1 cleanly!
        let mut cf_align = Vec::new();
        cf_align.extend_from_slice(&[1, 5, 3, 0, 0, 0]); // CellIs Greater cbf1=3 cbf2=0
        let flags1 = DXFN_FLAGS1_BASE | FLAG_ALIGN;
        cf_align.extend_from_slice(&flags1.to_le_bytes());
        cf_align.extend_from_slice(&DXFN_FLAGS2_BASE.to_le_bytes());
        cf_align.extend_from_slice(&[0u8; DXF_ALIGN_LEN]);
        cf_align.extend_from_slice(&[0x1E, 10, 0]); // PtgInt(10)
        assert!(!is_modeled_cf_record(CF, &cf_align));
        assert_eq!(formula_tokens(CF, &cf_align), Some(vec![&[0x1E, 10, 0][..]]));

        // CF with fProt=1 (2B) -> unmodeled, formula_tokens still works
        let mut cf_prot = Vec::new();
        cf_prot.extend_from_slice(&[1, 5, 3, 0, 0, 0]);
        cf_prot.extend_from_slice(&(DXFN_FLAGS1_BASE | FLAG_PROT).to_le_bytes());
        cf_prot.extend_from_slice(&DXFN_FLAGS2_BASE.to_le_bytes());
        cf_prot.extend_from_slice(&[0u8; DXF_PROT_LEN]);
        cf_prot.extend_from_slice(&[0x1E, 5, 0]);
        assert!(!is_modeled_cf_record(CF, &cf_prot));
        assert_eq!(formula_tokens(CF, &cf_prot), Some(vec![&[0x1E, 5, 0][..]]));

        // CF with fNfmt=1 -> unmodeled AND formula_tokens returns None
        let mut cf_nfmt = vec![1, 5, 3, 0, 0, 0];
        cf_nfmt.extend_from_slice(&(DXFN_FLAGS1_BASE | FLAG_NFMT).to_le_bytes());
        cf_nfmt.extend_from_slice(&DXFN_FLAGS2_BASE.to_le_bytes());
        assert!(!is_modeled_cf_record(CF, &cf_nfmt));
        assert!(formula_tokens(CF, &cf_nfmt).is_none());

        // CF with underline modified in DXFFnt -> unmodeled
        let mut cf_ul = vec![1, 5, 3, 0, 0, 0];
        cf_ul.extend_from_slice(&(DXFN_FLAGS1_BASE | FLAG_FONT).to_le_bytes());
        cf_ul.extend_from_slice(&DXFN_FLAGS2_BASE.to_le_bytes());
        let mut fb = [0u8; DXF_FONT_LEN];
        fb[64..68].copy_from_slice(&(-1i32).to_le_bytes());
        fb[76] = 1; // single underline
        fb[80..84].copy_from_slice(&(-1i32).to_le_bytes());
        fb[88..92].copy_from_slice(&0x9Au32.to_le_bytes());
        fb[92..96].copy_from_slice(&1u32.to_le_bytes());
        fb[96..100].copy_from_slice(&0u32.to_le_bytes()); // uls_mod = 0 (modified!)
        cf_ul.extend_from_slice(&fb);
        cf_ul.extend_from_slice(&[0x1E, 5, 0]);
        assert!(!is_modeled_cf_record(CF, &cf_ul));

        // CF with diagonal border modified -> unmodeled
        let mut cf_diag = vec![1, 5, 3, 0, 0, 0];
        let flags1 = (DXFN_FLAGS1_BASE | FLAG_BORD) & !FLAG_BORD_DIAG_TLBR_UNUSED;
        cf_diag.extend_from_slice(&flags1.to_le_bytes());
        cf_diag.extend_from_slice(&DXFN_FLAGS2_BASE.to_le_bytes());
        cf_diag.extend_from_slice(&[0u8; DXF_BORD_LEN]);
        cf_diag.extend_from_slice(&[0x1E, 5, 0]);
        assert!(!is_modeled_cf_record(CF, &cf_diag));

        // CF with non-solid pattern fill (fls = 2) -> unmodeled
        let mut cf_hatch = vec![1, 5, 3, 0, 0, 0];
        let flags1 = (DXFN_FLAGS1_BASE | FLAG_PATT) & !(FLAG_PATT_STYLE_UNUSED | FLAG_PATT_BG_UNUSED);
        cf_hatch.extend_from_slice(&flags1.to_le_bytes());
        cf_hatch.extend_from_slice(&DXFN_FLAGS2_BASE.to_le_bytes());
        cf_hatch.extend_from_slice(&(2u16 << 10).to_le_bytes());
        cf_hatch.extend_from_slice(&(ICV_AUTO_FG | (10u16 << 7)).to_le_bytes());
        cf_hatch.extend_from_slice(&[0x1E, 5, 0]);
        assert!(!is_modeled_cf_record(CF, &cf_hatch));
    }

    #[test]
    fn collection_tracks_condfmt_cf_pairing_and_rejects_strays() {
        let mut sh = Sheet::new("Pair");
        sh.cf.dxfs.push(Dxf { bold: true, ..Default::default() });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 3, 1)],
            rules: vec![
                CfRule {
                    kind: CfKind::CellIs { op: CfOp::Greater, a: "10".into(), b: String::new(), dxf: 0 },
                    stop: false,
                    priority: 1,
                },
                CfRule {
                    kind: CfKind::Expr { formula: "A1>0".into(), dxf: 0 },
                    stop: true,
                    priority: 2,
                },
            ],
            pivot: false,
        });
        let (_, recs) = roundtrip_sheet(&sh, &[]);

        // Valid CONDFMT(ccf=2) + CF + CF + CFEx + CFEx + EOF
        let mut col = Collection::default();
        for (tag, body) in &recs {
            assert!(col.observe(*tag, body), "record 0x{tag:04X} should succeed");
        }
        assert!(col.observe(EOF, &[]));

        // Truncated: CONDFMT(ccf=2) + only 1 CF + EOF -> false
        let mut col2 = Collection::default();
        assert!(col2.observe(recs[0].0, &recs[0].1));
        assert!(col2.observe(recs[1].0, &recs[1].1));
        assert!(!col2.observe(EOF, &[]));

        // Orphan CF without CONDFMT -> false
        let mut col3 = Collection::default();
        assert!(!col3.observe(CF, &recs[1].1));
    }

    #[test]
    fn skips_nested_chart_substream_and_handles_dangling_blocks_honestly() {
        let mut sh = Sheet::new("Nested");
        sh.cf.dxfs.push(Dxf { fill: Some([200, 220, 255]), ..Default::default() });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 0, 5, 2)],
            rules: vec![CfRule {
                kind: CfKind::CellIs { op: CfOp::Equal, a: "42".into(), b: String::new(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        let (_, recs) = roundtrip_sheet(&sh, &[]);

        let mut stream = Vec::new();
        let push = |out: &mut Vec<u8>, tag: u16, body: &[u8]| {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&(body.len() as u16).to_le_bytes());
            out.extend_from_slice(body);
        };
        push(&mut stream, BOF, &[0x00, 0x06, 0x10, 0x00]);
        // Nested chart BOF..EOF containing a bogus CF12 record — must be ignored!
        push(&mut stream, BOF, &[0x00, 0x06, 0x20, 0x00]);
        push(&mut stream, CF12, &[0x7A, 0x08, 0, 0]);
        push(&mut stream, EOF, &[]);
        for (tag, body) in &recs {
            push(&mut stream, *tag, body);
        }
        push(&mut stream, EOF, &[]);

        let mut ctx = DecodeContext::default();
        ctx.sheets.push("Nested".into());
        let (decoded, ok) = decode_sheet_cf(&stream, &crate::xls_style::DEFAULT_PALETTE, &[], &ctx);
        assert!(ok);
        assert_eq!(decoded, sh.cf);
    }

    #[test]
    fn condfmt_ccf_never_exceeds_three_and_chunks_four_and_seven_rules() {
        let make_block_sheet = |count: usize| -> Sheet {
            let mut sh = Sheet::new("MultiRule");
            let colors = [
                [255, 0, 0],
                [0, 176, 80],
                [0, 112, 192],
                [255, 192, 0],
                [112, 48, 160],
                [237, 125, 49],
                [68, 84, 106],
            ];
            let mut rules = Vec::with_capacity(count);
            for i in 0..count {
                let dxf = sh.cf.dxfs.len();
                sh.cf.dxfs.push(Dxf {
                    bold: i % 2 == 0,
                    fill: Some(colors[i % colors.len()]),
                    ..Default::default()
                });
                rules.push(CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: ((i + 1) * 10).to_string(),
                        b: String::new(),
                        dxf,
                    },
                    stop: i % 2 == 1,
                    priority: (i + 1) as u32,
                });
            }
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 9, 0)],
                rules,
                pivot: false,
            });
            sh
        };

        // 3 rules -> single CONDFMT(ccf=3), nid=1
        let sh3 = make_block_sheet(3);
        let mut wb3 = Workbook::new_blank();
        wb3.sheets[0] = sh3.clone();
        assert!(can_write(&wb3));
        let (dec3, recs3) = roundtrip_sheet(&sh3, &[]);
        let ccfs3: Vec<(usize, u16)> = recs3
            .iter()
            .filter(|(t, _)| *t == CONDFMT)
            .map(|(_, b)| {
                let p = parse_condfmt(b).unwrap();
                (p.ccf, p.nid)
            })
            .collect();
        assert_eq!(ccfs3, vec![(3, 1)]);
        assert_eq!(dec3, sh3.cf);

        // 4 rules -> two CONDFMT records: (ccf=3, nid=1) and (ccf=1, nid=2); NEVER ccf > 3
        let sh4 = make_block_sheet(4);
        let mut wb4 = Workbook::new_blank();
        wb4.sheets[0] = sh4.clone();
        assert!(can_write(&wb4));
        let (dec4, recs4) = roundtrip_sheet(&sh4, &[]);
        let ccfs4: Vec<(usize, u16)> = recs4
            .iter()
            .filter(|(t, _)| *t == CONDFMT)
            .map(|(_, b)| {
                let p = parse_condfmt(b).unwrap();
                assert!(
                    (1..=3).contains(&p.ccf),
                    "MS-XLS §2.4.58 violation: emitted ccf={}",
                    p.ccf
                );
                (p.ccf, p.nid)
            })
            .collect();
        assert_eq!(ccfs4, vec![(3, 1), (1, 2)]);
        // Verify CFEx records reference exact (nid, icf) pairs: (1,0), (1,1), (1,2), (2,0)
        let cfex_pairs: Vec<(u16, u16, u16, bool)> = recs4
            .iter()
            .filter(|(t, _)| *t == CFEX)
            .map(|(_, b)| {
                let e = parse_cfex_non_cf12(b, &crate::xls_style::DEFAULT_PALETTE, &[]).unwrap();
                (e.nid, e.icf, e.priority, e.stop)
            })
            .collect();
        assert_eq!(
            cfex_pairs,
            vec![
                (1, 0, 1, false),
                (1, 1, 2, true),
                (1, 2, 3, false),
                (2, 0, 4, true),
            ]
        );
        // Decoded sheet carries all 4 rules on A1:A10 with exact priorities, stops, thresholds & RGBs
        assert_eq!(dec4.blocks.len(), 2);
        assert_eq!(dec4.blocks[0].ranges, vec![(0, 0, 9, 0)]);
        assert_eq!(dec4.blocks[1].ranges, vec![(0, 0, 9, 0)]);
        let flat_rules: Vec<&CfRule> = dec4.blocks.iter().flat_map(|b| b.rules.iter()).collect();
        assert_eq!(flat_rules.len(), 4);
        for (i, r) in flat_rules.iter().enumerate() {
            assert_eq!(r.priority, (i + 1) as u32);
            assert_eq!(r.stop, i % 2 == 1);
            match &r.kind {
                CfKind::CellIs { op, a, dxf, .. } => {
                    assert_eq!(*op, CfOp::Greater);
                    assert_eq!(a, &((i + 1) * 10).to_string());
                    assert_eq!(dec4.dxfs[*dxf], sh4.cf.dxfs[i]);
                }
                other => panic!("expected CellIs, got {other:?}"),
            }
        }

        // 7 rules -> three CONDFMT records: ccf = [3, 3, 1]
        let sh7 = make_block_sheet(7);
        let (dec7, recs7) = roundtrip_sheet(&sh7, &[]);
        let ccfs7: Vec<(usize, u16)> = recs7
            .iter()
            .filter(|(t, _)| *t == CONDFMT)
            .map(|(_, b)| {
                let p = parse_condfmt(b).unwrap();
                assert!((1..=3).contains(&p.ccf));
                (p.ccf, p.nid)
            })
            .collect();
        assert_eq!(ccfs7, vec![(3, 1), (3, 2), (1, 3)]);
        let total7: usize = dec7.blocks.iter().map(|b| b.rules.len()).sum();
        assert_eq!(total7, 7);
    }

    #[test]
    fn encode_sheet_cf_supported_skips_only_unsupported_blocks_and_rules() {
        let mut sh = Sheet::new("Mixed");
        sh.cf.unknown_ext = true;
        sh.cf.dxfs.push(Dxf {
            bold: true,
            fill: Some([255, 235, 156]),
            ..Default::default()
        });
        sh.cf.dxfs.push(Dxf {
            color: Some([156, 0, 6]),
            ..Default::default()
        });
        // Block 0: 1 unsupported DataBar rule + 1 valid classic CellIs rule on same range
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 5, 0)],
            rules: vec![
                CfRule {
                    kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
                    stop: false,
                    priority: 1,
                },
                CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "50".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: true,
                    priority: 2,
                },
            ],
            pivot: false,
        });
        // Block 1: pure unsupported ColorScale block -> skipped completely
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 1, 5, 1)],
            rules: vec![CfRule {
                kind: CfKind::Scale {
                    points: vec![
                        (Cfvo::min(), [248, 105, 107]),
                        (Cfvo::max(), [99, 190, 123]),
                    ],
                },
                stop: false,
                priority: 3,
            }],
            pivot: false,
        });
        // Block 2: valid classic Expr block -> preserved with contiguous nid=2
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 2, 5, 2)],
            rules: vec![CfRule {
                kind: CfKind::Expr {
                    formula: "C1>0".into(),
                    dxf: 1,
                },
                stop: false,
                priority: 4,
            }],
            pivot: false,
        });

        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sh.clone();
        assert!(!can_write(&wb));
        assert_eq!(degraded_sheets(&wb), vec!["Mixed".to_string()]);

        let palette = crate::xls_style::DEFAULT_PALETTE;
        let mut alloc = |rgb: [u8; 3]| -> u8 {
            (8..64).find(|&i| palette[i] == rgb).unwrap_or(10) as u8
        };
        let sheet_names = vec![sh.name.clone()];
        let mut externs = Externs::default();
        let mut ns = NameSpace::default();
        let mut compiler = Compiler {
            sheets: &sheet_names,
            cur_sheet: 0,
            externs: &mut externs,
            names: &mut ns,
            books: &[],
            extra: Vec::new(),
        };
        let mut stream = Vec::new();
        encode_sheet_cf_supported(&sh, &mut compiler, &mut alloc, &mut |tag, body| {
            stream.extend_from_slice(&tag.to_le_bytes());
            stream.extend_from_slice(&(body.len() as u16).to_le_bytes());
            stream.extend_from_slice(body);
        })
        .unwrap();

        let mut ctx = DecodeContext::default();
        ctx.sheets = sheet_names;
        let (decoded, ok) = decode_sheet_cf(&stream, &palette, &[], &ctx);
        assert!(ok, "emitted subset must be 100% spec-valid and modeled");
        assert_eq!(decoded.blocks.len(), 2);
        assert_eq!(decoded.blocks[0].ranges, vec![(0, 0, 5, 0)]);
        assert_eq!(decoded.blocks[0].rules.len(), 1);
        assert_eq!(decoded.blocks[0].rules[0].priority, 2);
        assert!(decoded.blocks[0].rules[0].stop);
        assert_eq!(decoded.blocks[1].ranges, vec![(0, 2, 5, 2)]);
        assert_eq!(decoded.blocks[1].rules.len(), 1);
        assert_eq!(decoded.blocks[1].rules[0].priority, 4);
        assert!(!decoded.blocks[1].rules[0].stop);
    }

    #[test]
    fn biff8_cfex_resolves_theme_tint_with_custom_theme_palette() {
        let mut custom_palette = vec![[0u8; 3]; 12];
        // scheme_index(4)=4 (accent1), scheme_index(5)=5 (accent2), scheme_index(6)=6 (accent3)
        custom_palette[4] = [0x10, 0x50, 0x90];
        custom_palette[5] = [0xD0, 0x30, 0x20];
        custom_palette[6] = [0x20, 0x90, 0x40];

        let palette = crate::xls_style::DEFAULT_PALETTE;
        let bbox = (0u32, 0u32, 3u32, 0u32);

        // Minimal CONDFMT (0x01B0) for 1 rule on A1:A4 with nid=1
        let mut condfmt = Vec::new();
        condfmt.extend_from_slice(&1u16.to_le_bytes()); // ccf = 1
        condfmt.extend_from_slice(&((1u16 << 1) | 1).to_le_bytes()); // nid = 1, fNeedRecalc = 1
        push_ref8u(&mut condfmt, bbox);
        condfmt.extend_from_slice(&1u16.to_le_bytes()); // sqref count = 1
        push_ref8u(&mut condfmt, bbox);

        // Minimal CF (0x01B1): cellIs > 10 with minimal dxfn (solid pattern + top thin border + font block)
        let mut sh = Sheet::new("CFTheme");
        let dxf_base = Dxf {
            fill: Some([255, 0, 0]),
            color: Some([0, 0, 0]),
            border: Some(crate::cf::DxfBorder {
                sides: [None, None, Some(("thin".into(), [0, 0, 0])), None],
            }),
            ..Default::default()
        };
        sh.cf.dxfs.push(dxf_base.clone());
        let mut alloc = |rgb: [u8; 3]| -> u8 {
            (8..64).find(|&i| palette[i] == rgb).unwrap_or(10) as u8
        };
        let (dxfn, _, has_dxf) = encode_dxfn(&dxf_base, &mut alloc).unwrap();
        assert!(has_dxf);

        // Formula `10`: PtgInt(0x1E) + 10u16
        let f1 = [0x1Eu8, 10, 0];
        let mut cf_body = Vec::new();
        cf_body.push(1); // ct = cellIs
        cf_body.push(5); // cp = greaterThan
        cf_body.extend_from_slice(&(f1.len() as u16).to_le_bytes());
        cf_body.extend_from_slice(&0u16.to_le_bytes());
        cf_body.extend_from_slice(&dxfn);
        cf_body.extend_from_slice(&f1);

        // Hand-build CFEx (0x087B) with xclrType=3 (theme+tint) XFProps for fill, font, and top border.
        let tint_fill: i16 = 13107; // +0.4
        let tint_font: i16 = -8192; // -0.25
        let tint_bdr: i16 = 0;
        let build_cfex_theme = |props: &[(u16, u32, i16)]| -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&CFEX.to_le_bytes());
            out.extend_from_slice(&0x0001u16.to_le_bytes());
            push_ref8u(&mut out, bbox);
            out.extend_from_slice(&0u32.to_le_bytes()); // fIsCF12 = 0
            out.extend_from_slice(&1u16.to_le_bytes()); // nid = 1
            out.extend_from_slice(&0u16.to_le_bytes()); // icf = 0
            out.push(5); // cp = greaterThan
            out.push(0); // template = cellIs
            out.extend_from_slice(&1u16.to_le_bytes()); // priority = 1
            out.push(0x01); // active, stop=false
            out.push(1); // bHasDxf = 1
            let xfprops_len = 8 + props.len() * 20;
            out.extend_from_slice(&((dxfn.len() + xfprops_len) as u32).to_le_bytes());
            out.extend_from_slice(&dxfn);
            out.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF, 0x00, 0x00]);
            out.extend_from_slice(&(props.len() as u16).to_le_bytes());
            for &(prop_type, theme_idx, tint) in props {
                out.extend_from_slice(&prop_type.to_le_bytes());
                out.extend_from_slice(&20u16.to_le_bytes()); // cb = 20
                out.extend_from_slice(&3u16.to_le_bytes()); // xclrType = theme
                out.extend_from_slice(&tint.to_le_bytes());
                out.extend_from_slice(&theme_idx.to_le_bytes());
                out.extend_from_slice(&[0u8; 8]);
            }
            out.push(16);
            out.extend_from_slice(&[0u8; 16]);
            out
        };

        let cfex_valid = build_cfex_theme(&[
            (XFPROP_FILL_BG, 4, tint_fill),
            (XFPROP_FONT_COLOR, 5, tint_font),
            (XFPROP_BORD_TOP, 6, tint_bdr),
        ]);
        assert!(
            is_modeled_cf_record(CFEX, &cfex_valid),
            "CFEx with valid xclrType=3 theme+tint must be modeled"
        );
        let cfex_bad_idx = build_cfex_theme(&[(XFPROP_FILL_BG, 99, 0)]);
        assert!(
            !is_modeled_cf_record(CFEX, &cfex_bad_idx),
            "CFEx with out-of-range theme index must report unmodeled"
        );

        let mut stream = Vec::new();
        for (tag, body) in [(CONDFMT, &condfmt), (CF, &cf_body), (CFEX, &cfex_valid)] {
            stream.extend_from_slice(&tag.to_le_bytes());
            stream.extend_from_slice(&(body.len() as u16).to_le_bytes());
            stream.extend_from_slice(body);
        }

        let mut ctx = DecodeContext::default();
        ctx.sheets = vec!["CFTheme".into()];
        let (decoded, ok) = decode_sheet_cf(&stream, &palette, &custom_palette, &ctx);
        assert!(ok, "CFEx theme+tint stream must decode cleanly");
        let CfKind::CellIs { dxf, .. } = &decoded.blocks[0].rules[0].kind else {
            panic!("expected CellIs rule");
        };
        let got = &decoded.dxfs[*dxf];
        let want_fill = crate::style_theme::tint_rgb(custom_palette[4], f32::from(tint_fill) / 32767.0);
        let want_font = crate::style_theme::tint_rgb(custom_palette[5], f32::from(tint_font) / 32767.0);
        let want_bdr = custom_palette[6];
        assert_eq!(got.fill, Some(want_fill), "CFEx theme+tint fill");
        assert_eq!(got.color, Some(want_font), "CFEx theme+tint font");
        assert_eq!(
            got.border.as_ref().expect("border").sides[2].as_ref().map(|(_, c)| *c),
            Some(want_bdr),
            "CFEx theme top border"
        );
    }

    #[test]
    fn h18_decode_sheet_cf_reassembles_continued_condfmt() {
        let palette = crate::xls_style::DEFAULT_PALETTE;
        let count: u16 = 1030;
        let mut condfmt = Vec::with_capacity(14 + usize::from(count) * 8);
        condfmt.extend_from_slice(&1u16.to_le_bytes()); // ccf = 1
        condfmt.extend_from_slice(&((1u16 << 1) | 1).to_le_bytes()); // nid = 1
        push_ref8u(&mut condfmt, (0, 0, u32::from(count - 1), 0));
        condfmt.extend_from_slice(&count.to_le_bytes());
        for r in 0..u32::from(count) {
            push_ref8u(&mut condfmt, (r, 0, r, 0));
        }
        assert_eq!(condfmt.len(), 14 + 1030 * 8);

        let f1 = [0x1Eu8, 10, 0]; // PtgInt(10)
        let mut cf_body = Vec::new();
        cf_body.push(1); // ct = cellIs
        cf_body.push(5); // cp = greaterThan
        cf_body.extend_from_slice(&(f1.len() as u16).to_le_bytes());
        cf_body.extend_from_slice(&0u16.to_le_bytes());
        cf_body.extend_from_slice(&DXFN_FLAGS1_BASE.to_le_bytes());
        cf_body.extend_from_slice(&DXFN_FLAGS2_BASE.to_le_bytes());
        cf_body.extend_from_slice(&f1);

        let mut stream = Vec::new();
        for (tag, part) in [
            (CONDFMT, &condfmt[..8222]),
            (CONTINUE, &condfmt[8222..]),
            (CF, cf_body.as_slice()),
        ] {
            stream.extend_from_slice(&tag.to_le_bytes());
            stream.extend_from_slice(&(part.len() as u16).to_le_bytes());
            stream.extend_from_slice(part);
        }

        let mut ctx = DecodeContext::default();
        ctx.sheets = vec!["BigCF".into()];
        let (decoded, ok) = decode_sheet_cf(&stream, &palette, &[], &ctx);
        assert!(ok, "continued CONDFMT + CF must decode cleanly as fully modeled");
        assert_eq!(decoded.blocks.len(), 1);
        assert_eq!(decoded.blocks[0].ranges.len(), 1030);
        assert_eq!(decoded.blocks[0].ranges[0], (0, 0, 0, 0));
        assert_eq!(decoded.blocks[0].ranges[1029], (1029, 0, 1029, 0));
        assert_eq!(decoded.blocks[0].rules.len(), 1);
    }
}
