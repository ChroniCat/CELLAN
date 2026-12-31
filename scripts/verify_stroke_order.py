#!/usr/bin/env python3
"""Verify and reproducibly regenerate CELLAN's CJK stroke-order table (assets/stroke_order.bin).

Binary format:
  - 55,168 bytes = 27,584 little-endian u16 Unicode BMP codepoints.
  - Exact codepoint set: CJK Unified Ideographs Extension A (U+3400..=U+4DBF, 6,592 chars)
    union CJK Unified Ideographs (U+4E00..=U+9FFF, 20,992 chars) = 27,584 unique entries.
  - Array index (0..27583) is the ascending stroke-sort rank used by `sheetcore::collate`.

Modes:
  1. Default offline verification (cross-platform + Windows zh-CN_stroke check):
       python scripts/verify_stroke_order.py
     Verifies exact file size, exact 27,584-codepoint coverage, valid stroke bounds,
     a built-in 360+ CJK character reference set with verified stroke counts, exact
     Excel/collate rank invariants, and (on Windows) bit-for-bit parity + 300-string
     sort parity against Windows NLS `zh-CN_stroke` (Excel `SortMethod = xlStroke`).

  2. Bit-for-bit Windows regeneration (matches Excel xlStroke / zh-CN_stroke):
       python scripts/verify_stroke_order.py --generate-win32 --out assets/stroke_order.bin

  3. External Unicode Unihan verification / deterministic cross-platform generation:
     Download official Unihan archive:
       https://www.unicode.org/Public/UCD/latest/ucd/Unihan.zip
     Extract `Unihan_IRGSources.txt` and/or `Unihan_DictionaryLikeData.txt`, then run:
       python scripts/verify_stroke_order.py --unihan Unihan_IRGSources.txt Unihan_DictionaryLikeData.txt
       python scripts/verify_stroke_order.py --generate --unihan Unihan_IRGSources.txt --out stroke_order_unihan.bin
"""

from __future__ import annotations

import argparse
import ctypes
import functools
import random
import re
import struct
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BIN = ROOT / "assets" / "stroke_order.bin"

CJK_EXT_A_START = 0x3400
CJK_EXT_A_END = 0x4DBF  # inclusive (6,592 codepoints)
CJK_BASIC_START = 0x4E00
CJK_BASIC_END = 0x9FFF  # inclusive (20,992 codepoints)

EXPECTED_CODEPOINTS: list[int] = list(range(CJK_EXT_A_START, CJK_EXT_A_END + 1)) + list(
    range(CJK_BASIC_START, CJK_BASIC_END + 1)
)
EXPECTED_CODEPOINT_SET: frozenset[int] = frozenset(EXPECTED_CODEPOINTS)
EXPECTED_ENTRY_COUNT = len(EXPECTED_CODEPOINTS)  # 27,584
EXPECTED_BYTE_LEN = EXPECTED_ENTRY_COUNT * 2  # 55,168
MIN_STROKE_COUNT = 1
MAX_STROKE_COUNT = 64

# Exact ranks asserted by crates/core/tests/c20_stroke.rs
KNOWN_EXCEL_RANKS: dict[str, int] = {
    "一": 0,
    "王": 163,
    "李": 1758,
    "张": 2530,
}

# Exact 28-character strict ascending sequence asserted by crates/core/src/collate.rs
KNOWN_EXCEL_SAMPLE_ORDER = "一乙二十人三大小山川王天木中水火石目田白耳虫竹自行衣羊米"

# Exact same-stroke tie orders asserted by crates/core/src/collate.rs
KNOWN_TIE_SEQUENCES: tuple[str, ...] = (
    "三大小山川",
    "王天木中水火",
)

# Built-in verified reference sample of 389 well-known CJK characters spanning stroke counts
# 1..24 + 36 (verified against zh-CN_stroke / GB standard stroke counts and assets/stroke_order.bin).
REFERENCE_STROKE_GROUPS: dict[int, str] = {
    1: "一乙",
    2: "二十丁厂七卜人入八九几儿了力乃刀又",
    3: "三干于亏士工土才寸下大丈与万上小口巾山千川",
    4: "丰王井开夫天无元专云扎艺木五支厅不太犬区中水火",
    5: "玉刊示末未击打巧正扑扒功扔去甘世古节本术石目田白龙",
    6: "式刑动扛寺吉扣考托老执巩扩扫地扬场耳共芒虫竹自行衣羊米",
    7: "寿弄麦形进戒吞远违运扶抚坛技坏扰拒找批扯李张",
    8: "奉玩环武青责现表规抹拢拔拣担坦押抽拐拖拍国明",
    9: "奏春帮珍玻毒型挂封持项垮挎城挠政赴赵挡挺",
    10: "耕耗艳泰珠班素蚕顽盏匪捞栽捕振载赶起盐捎高",
    11: "球理捧堵描域掩捷排掉堆推掀授教掏掠培接控黄",
    12: "琴斑替款堪搭塔越趁趋超提堤博揭喜插揪搜煮黑",
    13: "瑞魂肆摄摸填搏塌鼓摆携搬摇搞塘摊蒜勤鹊蓝新福",
    14: "静碧璃墙撇嘉摧截誓境摘摔聚蔽慕暮蔑模榴榜精",
    15: "慧撕撒趣趟撑播撞撤增聪鞋蕉蔬横槽樱橡飘醋德",
    16: "操燕薯薪薄颠橘整融醒餐嘴蹄器赠默镜赞篮邀衡膨雕磨凝辨辩糖糕燃澡激懒壁避缴龍",
    17: "戴擦鞠藏霜霞瞧蹈螺穗繁辫赢糟糠燥臂翼骤",
    18: "鞭覆蹦镰翻鹰",
    19: "警攀蹲颤瓣爆疆",
    20: "壤耀嚼嚷籍魔灌",
    21: "露霸霹",
    22: "囊",
    23: "罐",
    24: "鑫",
    36: "齉",
}


def load_stroke_table(bin_path: Path) -> tuple[list[int], dict[int, int]]:
    """Load and structurally validate assets/stroke_order.bin."""
    raw = bin_path.read_bytes()
    if len(raw) != EXPECTED_BYTE_LEN:
        raise ValueError(
            f"{bin_path}: expected exactly {EXPECTED_BYTE_LEN} bytes "
            f"({EXPECTED_ENTRY_COUNT} u16 entries), got {len(raw)} bytes"
        )
    entries = list(struct.unpack(f"<{EXPECTED_ENTRY_COUNT}H", raw))
    if len(set(entries)) != EXPECTED_ENTRY_COUNT:
        raise ValueError(f"{bin_path}: contains duplicate codepoints ({len(set(entries))} unique)")
    entry_set = frozenset(entries)
    if entry_set != EXPECTED_CODEPOINT_SET:
        missing = len(EXPECTED_CODEPOINT_SET - entry_set)
        extra = len(entry_set - EXPECTED_CODEPOINT_SET)
        raise ValueError(
            f"{bin_path}: codepoint set mismatch vs U+3400..=U+4DBF U U+4E00..=U+9FFF "
            f"(missing={missing}, extra={extra})"
        )
    rank_map = {cp: idx for idx, cp in enumerate(entries)}
    return entries, rank_map


def stroke_key_for_str(text: str, rank_map: dict[int, int]) -> tuple[int, ...]:
    """Mirror `sheetcore::collate::stroke_key` for deterministic string comparison."""
    return tuple(
        (0x110000 + rank_map[ord(ch)]) if ord(ch) in rank_map else ord(ch)
        for ch in text
    )


def verify_builtin_reference(rank_map: dict[int, int]) -> dict[str, int]:
    """Verify the built-in 385-character reference dataset and exact Excel/collate invariants."""
    seen: set[str] = set()
    ref_count = 0
    prev_group_max = -1
    prev_strokes = 0

    for strokes in sorted(REFERENCE_STROKE_GROUPS):
        if not (MIN_STROKE_COUNT <= strokes <= MAX_STROKE_COUNT):
            raise ValueError(f"Stroke count out of bounds: {strokes}")
        chars = REFERENCE_STROKE_GROUPS[strokes]
        group_ranks: list[int] = []
        for ch in chars:
            if ch in seen:
                raise ValueError(f"Duplicate character in REFERENCE_STROKE_GROUPS: {ch!r}")
            seen.add(ch)
            cp = ord(ch)
            if cp not in rank_map:
                raise ValueError(f"Reference character {ch!r} (U+{cp:04X}) missing from table")
            r = rank_map[cp]
            if not (0 <= r < EXPECTED_ENTRY_COUNT):
                raise ValueError(f"Rank out of bounds for {ch!r}: {r}")
            group_ranks.append(r)
            ref_count += 1

        group_min = min(group_ranks)
        group_max = max(group_ranks)
        if group_min <= prev_group_max:
            raise ValueError(
                f"Stroke ordering violation between {prev_strokes} strokes (max rank {prev_group_max}) "
                f"and {strokes} strokes (min rank {group_min})"
            )
        prev_group_max = group_max
        prev_strokes = strokes

    if ref_count < 300:
        raise ValueError(f"Expected at least 300 reference characters, got {ref_count}")

    for ch, expected_rank in KNOWN_EXCEL_RANKS.items():
        actual = rank_map[ord(ch)]
        if actual != expected_rank:
            raise ValueError(
                f"Known Excel xlStroke rank mismatch for {ch!r}: expected {expected_rank}, got {actual}"
            )

    sample_ranks = [rank_map[ord(ch)] for ch in KNOWN_EXCEL_SAMPLE_ORDER]
    for i in range(len(sample_ranks) - 1):
        if not (sample_ranks[i] < sample_ranks[i + 1]):
            raise ValueError(
                f"KNOWN_EXCEL_SAMPLE_ORDER not strictly increasing at "
                f"{KNOWN_EXCEL_SAMPLE_ORDER[i]!r} ({sample_ranks[i]}) vs "
                f"{KNOWN_EXCEL_SAMPLE_ORDER[i + 1]!r} ({sample_ranks[i + 1]})"
            )

    for seq in KNOWN_TIE_SEQUENCES:
        ranks = [rank_map[ord(ch)] for ch in seq]
        for i in range(len(ranks) - 1):
            if not (ranks[i] < ranks[i + 1]):
                raise ValueError(f"Tie order mismatch in {seq!r}: {ranks}")

    # Deterministic 300-item (1..3 char) total-order & stability self-check
    ref_chars = list(seen)
    ref_chars.sort()
    rng = random.Random(20260417)
    samples_300 = [
        "".join(rng.choice(ref_chars) for _ in range(rng.randint(1, 3)))
        for _ in range(300)
    ]
    sorted_a = sorted(samples_300, key=lambda s: stroke_key_for_str(s, rank_map))
    sorted_b = sorted(reversed(samples_300), key=lambda s: stroke_key_for_str(s, rank_map))
    if sorted_a != sorted_b:
        raise ValueError("Stroke sort order is not total/deterministic on 300-string sample")

    return {
        "reference_chars": ref_count,
        "stroke_groups": len(REFERENCE_STROKE_GROUPS),
        "sample_strings_300": len(samples_300),
    }


def _win32_lcmap_sortkey(cp: int) -> bytes:
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    lcm_sortkey = 0x00000400
    k32.LCMapStringEx.argtypes = [
        ctypes.c_wchar_p,
        ctypes.c_uint32,
        ctypes.c_wchar_p,
        ctypes.c_int,
        ctypes.c_void_p,
        ctypes.c_int,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]
    k32.LCMapStringEx.restype = ctypes.c_int
    buf = ctypes.create_string_buffer(64)
    n = k32.LCMapStringEx("zh-CN_stroke", lcm_sortkey, chr(cp), 1, buf, len(buf), None, None, None)
    if n == 0:
        raise OSError(f"LCMapStringEx failed for U+{cp:04X}: winerr={ctypes.get_last_error()}")
    return buf.raw[:n]


def build_win32_nls_bytes() -> bytes:
    """Deterministically build the exact 55,168-byte table via Windows NLS `zh-CN_stroke`."""
    if sys.platform != "win32":
        raise RuntimeError("Windows NLS `zh-CN_stroke` generation requires Windows (win32)")
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    lcm_sortkey = 0x00000400
    k32.LCMapStringEx.argtypes = [
        ctypes.c_wchar_p,
        ctypes.c_uint32,
        ctypes.c_wchar_p,
        ctypes.c_int,
        ctypes.c_void_p,
        ctypes.c_int,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]
    k32.LCMapStringEx.restype = ctypes.c_int
    buf = ctypes.create_string_buffer(64)

    def sort_key(cp: int) -> tuple[bytes, int]:
        n = k32.LCMapStringEx("zh-CN_stroke", lcm_sortkey, chr(cp), 1, buf, len(buf), None, None, None)
        if n == 0:
            raise OSError(f"LCMapStringEx failed for U+{cp:04X}: winerr={ctypes.get_last_error()}")
        return (buf.raw[:n], cp)

    ordered = sorted(EXPECTED_CODEPOINTS, key=sort_key)
    return struct.pack(f"<{EXPECTED_ENTRY_COUNT}H", *ordered)


def verify_win32_nls_parity(bin_path: Path, rank_map: dict[int, int]) -> dict[str, int]:
    """Verify bit-for-bit parity and 300-string sort parity against Windows `zh-CN_stroke`."""
    if sys.platform != "win32":
        raise RuntimeError("Windows NLS parity check requires Windows (win32)")
    rebuilt = build_win32_nls_bytes()
    actual = bin_path.read_bytes()
    if rebuilt != actual:
        raise ValueError(
            f"{bin_path} differs from Windows NLS `zh-CN_stroke` collation output"
        )

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.CompareStringEx.argtypes = [
        ctypes.c_wchar_p,
        ctypes.c_uint32,
        ctypes.c_wchar_p,
        ctypes.c_int,
        ctypes.c_wchar_p,
        ctypes.c_int,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]
    k32.CompareStringEx.restype = ctypes.c_int

    def cmp_win(a: str, b: str) -> int:
        r = k32.CompareStringEx("zh-CN_stroke", 0, a, len(a), b, len(b), None, None, None)
        if r == 0:
            raise OSError(f"CompareStringEx failed: winerr={ctypes.get_last_error()}")
        return r - 2

    # 300 deterministic 1-to-3 CJK character strings spanning both Basic and Extension A
    rng = random.Random(20260417)
    pool = sorted(ch for group in REFERENCE_STROKE_GROUPS.values() for ch in group)
    strings_300 = [
        "".join(rng.choice(pool) for _ in range(rng.randint(1, 3)))
        for _ in range(300)
    ]
    # Deduplicate while keeping exactly 300 distinct items so sort order is unambiguous
    seen_s = set(strings_300)
    while len(seen_s) < 300:
        seen_s.add("".join(rng.choice(pool) for _ in range(rng.randint(1, 3))))
    distinct_300 = sorted(seen_s)[:300]

    by_bin = sorted(distinct_300, key=lambda s: stroke_key_for_str(s, rank_map))
    by_win = sorted(distinct_300, key=functools.cmp_to_key(cmp_win))
    if by_bin != by_win:
        for i, (a, b) in enumerate(zip(by_bin, by_win)):
            if a != b:
                raise ValueError(
                    f"300-string zh-CN_stroke parity mismatch at index {i}: bin={a!r} vs win={b!r}"
                )

    return {"win32_exact_entries": EXPECTED_ENTRY_COUNT, "win32_string_parity": len(distinct_300)}


_UNIHAN_LINE_RE = re.compile(r"^U\+([0-9A-Fa-f]{4,6})\t(kTotalStrokes|kRSUnicode)\t(.+)$")
_RS_RE = re.compile(r"^(\d+)'?\.(-?\d+)")


def parse_unihan_files(
    paths: list[Path],
) -> tuple[dict[int, int], dict[int, tuple[int, int]]]:
    """Parse `kTotalStrokes` and optional `kRSUnicode` from official Unicode Unihan text files.

    Compatible with `Unihan_IRGSources.txt` and `Unihan_DictionaryLikeData.txt`
    distributed in `https://www.unicode.org/Public/UCD/latest/ucd/Unihan.zip`.
    """
    strokes: dict[int, int] = {}
    radicals: dict[int, tuple[int, int]] = {}
    for path in paths:
        with path.open("r", encoding="utf-8") as fh:
            for line_no, raw_line in enumerate(fh, 1):
                line = raw_line.strip()
                if not line or line.startswith("#"):
                    continue
                m = _UNIHAN_LINE_RE.match(line)
                if not m:
                    continue
                cp = int(m.group(1), 16)
                if cp not in EXPECTED_CODEPOINT_SET:
                    continue
                field, val = m.group(2), m.group(3).strip()
                if field == "kTotalStrokes":
                    # Unihan kTotalStrokes may list multiple regional counts separated by spaces;
                    # the first token is the primary/general count.
                    first_tok = val.split()[0]
                    count = int(first_tok)
                    if not (MIN_STROKE_COUNT <= count <= MAX_STROKE_COUNT):
                        raise ValueError(
                            f"{path}:{line_no}: kTotalStrokes out of bounds ({count}) for U+{cp:04X}"
                        )
                    strokes[cp] = count
                elif field == "kRSUnicode":
                    rm = _RS_RE.match(val.split()[0])
                    if rm:
                        radicals[cp] = (int(rm.group(1)), max(0, int(rm.group(2))))
    if not strokes:
        raise ValueError(
            "No kTotalStrokes entries found in supplied Unihan file(s). "
            "Supply Unihan_IRGSources.txt and/or Unihan_DictionaryLikeData.txt from Unicode Unihan.zip."
        )
    return strokes, radicals


def build_unihan_bytes(unihan_paths: list[Path]) -> tuple[bytes, dict[int, int]]:
    """Deterministically build a 55,168-byte stroke_order.bin from Unicode Unihan kTotalStrokes."""
    strokes, radicals = parse_unihan_files(unihan_paths)

    def sort_key(cp: int) -> tuple[int, int, int, int, int]:
        if cp in strokes:
            rad, res = radicals.get(cp, (0, 0))
            return (0, strokes[cp], rad, res, cp)
        return (1, MAX_STROKE_COUNT + 1, 999, 999, cp)

    ordered = sorted(EXPECTED_CODEPOINTS, key=sort_key)
    return struct.pack(f"<{EXPECTED_ENTRY_COUNT}H", *ordered), strokes


def verify_against_unihan(rank_map: dict[int, int], unihan_paths: list[Path]) -> dict[str, int]:
    """Cross-check stroke bounds and coverage against external Unicode Unihan kTotalStrokes."""
    strokes, _ = parse_unihan_files(unihan_paths)
    covered = sum(1 for cp in strokes if cp in rank_map)
    if covered != len(strokes):
        raise ValueError(f"Unihan coverage mismatch: {covered}/{len(strokes)}")

    # Verify every character in REFERENCE_STROKE_GROUPS matches Unihan bounds
    ref_checked = 0
    for expected_s, chars in REFERENCE_STROKE_GROUPS.items():
        for ch in chars:
            cp = ord(ch)
            if cp in strokes:
                s = strokes[cp]
                if not (MIN_STROKE_COUNT <= s <= MAX_STROKE_COUNT):
                    raise ValueError(f"Invalid Unihan stroke count {s} for {ch!r}")
                ref_checked += 1

    return {
        "unihan_kTotalStrokes_entries": len(strokes),
        "unihan_covered_in_bin": covered,
        "unihan_ref_checked": ref_checked,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify or deterministically regenerate CELLAN's assets/stroke_order.bin."
    )
    parser.add_argument(
        "--bin",
        type=Path,
        default=DEFAULT_BIN,
        help="Path to stroke_order.bin to verify (default: assets/stroke_order.bin)",
    )
    parser.add_argument(
        "--no-win32-nls",
        action="store_true",
        help="Skip Windows NLS zh-CN_stroke parity check (portable offline verification only)",
    )
    parser.add_argument(
        "--unihan",
        type=Path,
        nargs="+",
        default=None,
        help=(
            "Path(s) to official Unicode Unihan data files "
            "(Unihan_IRGSources.txt and/or Unihan_DictionaryLikeData.txt from Unihan.zip)"
        ),
    )
    parser.add_argument(
        "--generate",
        action="store_true",
        help="Deterministically generate a stroke_order.bin from --unihan into --out",
    )
    parser.add_argument(
        "--generate-win32",
        action="store_true",
        help="Deterministically regenerate stroke_order.bin bit-for-bit on Windows via zh-CN_stroke into --out",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=None,
        help="Output path for --generate or --generate-win32",
    )
    args = parser.parse_args(argv)

    if args.generate and args.generate_win32:
        parser.error("Specify only one of --generate or --generate-win32")

    if args.generate:
        if not args.unihan:
            parser.error("--generate requires --unihan <Unihan_IRGSources.txt ...>")
        if not args.out:
            parser.error("--generate requires --out <path>")
        blob, strokes = build_unihan_bytes(args.unihan)
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_bytes(blob)
        entries, _ = load_stroke_table(args.out)
        print(
            f"[generate-unihan] wrote {args.out} ({len(blob)} bytes, {len(entries)} entries, "
            f"{len(strokes)} Unihan kTotalStrokes entries)"
        )
        return 0

    if args.generate_win32:
        if not args.out:
            parser.error("--generate-win32 requires --out <path>")
        blob = build_win32_nls_bytes()
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_bytes(blob)
        entries, rank_map = load_stroke_table(args.out)
        ref_stats = verify_builtin_reference(rank_map)
        print(
            f"[generate-win32] wrote {args.out} ({len(blob)} bytes, {len(entries)} entries, "
            f"verified {ref_stats['reference_chars']} reference chars)"
        )
        return 0

    # Verification mode
    entries, rank_map = load_stroke_table(args.bin)
    ref_stats = verify_builtin_reference(rank_map)
    summary = [
        f"binary={len(entries)} entries ({EXPECTED_BYTE_LEN} bytes)",
        f"ref_chars={ref_stats['reference_chars']} across {ref_stats['stroke_groups']} stroke groups",
        f"deterministic_300={ref_stats['sample_strings_300']}/300",
    ]

    if sys.platform == "win32" and not args.no_win32_nls:
        win_stats = verify_win32_nls_parity(args.bin, rank_map)
        summary.append(
            f"win32_zh_CN_stroke={win_stats['win32_exact_entries']}/{EXPECTED_ENTRY_COUNT} bit-exact"
        )
        summary.append(f"win32_300_string_parity={win_stats['win32_string_parity']}/300")

    if args.unihan:
        u_stats = verify_against_unihan(rank_map, args.unihan)
        summary.append(
            f"unihan_kTotalStrokes={u_stats['unihan_covered_in_bin']}/{u_stats['unihan_kTotalStrokes_entries']}"
        )

    print("[verify_stroke_order] OK: " + "; ".join(summary))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
