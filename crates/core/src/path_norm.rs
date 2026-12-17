//! 路径与文件名的 Unicode NFC（Canonical Composition）归一化工具。
//!
//! macOS（APFS / HFS+）以及部分跨平台 SMB / WebDAV 挂载点会将含重音拉丁字母（如 `é`）、
//! 日语浊音/半浊音假名（如 `が`、`ぽ`）、韩语谚文音节等文件名存储或枚举为 NFD 分解序列
//!（例如 `が` = `U+304B U+3099`），而 Windows（NTFS）、Linux 桌面输入法及 OOXML 工作簿公式
//! 通常使用 NFC 预组合序列（`U+304C`）。
//!
//! 在不篡改底层 OS 原始文件句柄路径的前提下，对跨端协作锁侧车名、防篡改审计路径哈希、
//! 本地增量备份库 `doc_id`、最近打开去重、单实例标签页匹配、跨表外链解析以及 UI 显示名
//! 统一执行 NFC 归一化，保证同一物理文档在 Windows / macOS / Linux 下产生完全一致的标识符与比对结果。
//! 对已处于 ASCII 或 NFC 形态的输入走零分配借用快路径（`Cow::Borrowed`），保持现有 Windows 路径哈希 100% 兼容。

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use unicode_normalization::{UnicodeNormalization, is_nfc};

/// 将 UTF-8 字符串归一化为 Unicode NFC。
///
/// 若输入全为 ASCII 或已满足 NFC（Windows 与绝大多数 Linux 路径的常态），
/// 直接零分配返回 `Cow::Borrowed(s)`。
#[inline]
pub fn normalize_nfc(s: &str) -> Cow<'_, str> {
    if s.is_ascii() || is_nfc(s) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.nfc().collect())
    }
}

/// 将 UTF-8 字符串归一化为拥有所有权的 NFC `String`。
#[inline]
pub fn normalize_nfc_owned(s: &str) -> String {
    normalize_nfc(s).into_owned()
}

/// 将 UTF-8 字符串归一化为 Unicode NFD（供跨平台一致性校验或分解态路径测试构造使用）。
#[inline]
pub fn normalize_nfd_owned(s: &str) -> String {
    if s.is_ascii() {
        s.to_owned()
    } else {
        s.nfd().collect()
    }
}

/// 将 `OsStr` 归一化为 Unicode NFC。
///
/// - 若为合法 UTF-8 且已是 ASCII/NFC，零分配返回 `Cow::Borrowed`；
/// - 若为合法 UTF-8 且含 NFD 分解序列，返回 NFC 化后的 `Cow::Owned(OsString)`；
/// - 若包含非 UTF-8 原始字节（如部分 Unix 原始字节路径或未配对代理项），原样借用返回，绝不发生有损替换。
#[inline]
pub fn normalize_os_str_nfc(s: &OsStr) -> Cow<'_, OsStr> {
    match s.to_str() {
        Some(utf8) => match normalize_nfc(utf8) {
            Cow::Borrowed(_) => Cow::Borrowed(s),
            Cow::Owned(nfc) => Cow::Owned(OsString::from(nfc)),
        },
        None => Cow::Borrowed(s),
    }
}

/// 将 `Path` 归一化为 Unicode NFC。
///
/// 当路径为合法 UTF-8 且已是 ASCII/NFC（或含非 UTF-8 原始字节）时零分配返回 `Cow::Borrowed(path)`。
#[inline]
pub fn normalize_path_nfc(path: &Path) -> Cow<'_, Path> {
    match normalize_os_str_nfc(path.as_os_str()) {
        Cow::Borrowed(_) => Cow::Borrowed(path),
        Cow::Owned(os) => Cow::Owned(PathBuf::from(os)),
    }
}

/// 提取路径末尾文件名并归一化为 NFC，适合 UI 展示、审计摘要、历史备份后缀与外链匹配。
#[inline]
pub fn file_name_lossy_nfc(path: &Path) -> Option<String> {
    path.file_name()
        .map(|n| normalize_nfc_owned(&n.to_string_lossy()))
}

/// 提取路径末尾不含扩展名的主干名并归一化为 NFC。
#[inline]
pub fn file_stem_lossy_nfc(path: &Path) -> Option<String> {
    path.file_stem()
        .map(|n| normalize_nfc_owned(&n.to_string_lossy()))
}

/// NFC 归一化后的区分大小写字符串相等判定（ASCII 走零分配直接相等比对）。
#[inline]
pub fn eq_nfc(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return false;
    }
    normalize_nfc(a) == normalize_nfc(b)
}

/// NFC 归一化后的不区分大小写字符串相等判定（ASCII 走零分配快路径，非 ASCII 支持完整 Unicode 小写比对）。
#[inline]
pub fn eq_nfc_case_insensitive(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    let na = normalize_nfc(a);
    let nb = normalize_nfc(b);
    if na == nb {
        return true;
    }
    na.to_lowercase() == nb.to_lowercase()
}

/// 判断单个字符是否属于严格无大小写、起始字符（`ccc == 0`）且在 NFC 与 NFD 下恒为自身的码位
///（涵盖标准中日韩统一表意文字及不可再分解的基础假名，自动排除浊音/半浊音假名、结合浊点、谚文音节与兼容汉字）。
///
/// 满足该性质的连续子串若出现在 `NFC(s)` 中，则必然同样以完全相同的 UTF-8 字节连续出现在任意混合 NFC/NFD 的原始字符串 `s` 中，
/// 可安全用作跨表公式扫描的零分配预过滤锚点。
#[inline]
pub fn is_nfc_nfd_invariant_caseless_char(ch: char) -> bool {
    if !matches!(
        ch,
        '\u{3041}'..='\u{3096}'
            | '\u{30A1}'..='\u{30FA}'
            | '\u{30FC}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
    ) {
        return false;
    }
    let mut buf = [0u8; 4];
    let s: &str = ch.encode_utf8(&mut buf);
    let mut nfd = s.nfd();
    nfd.next() == Some(ch) && nfd.next().is_none()
}

/// 在指定目录 `dir` 中解析目标子文件名 `file_name`：
/// 1. 优先直接探测 `dir.join(file_name)`（零目录枚举开销，覆盖本地 NTFS 与默认 APFS）；
/// 2. 若未直接命中（如区分大小写的 APFS 卷、Linux 文件系统或跨端 SMB 上以 NFD 字节存储的同名文件），
///    扫描 `dir` 顶层条目（最多 `max_entries` 项），优先返回 NFC 精确匹配项，其次返回 NFC 不区分大小写匹配项。
pub fn resolve_child_in_dir_nfc(
    dir: &Path,
    file_name: &str,
    max_entries: usize,
) -> Option<PathBuf> {
    if dir.as_os_str().is_empty() || file_name.is_empty() {
        return None;
    }
    let direct = dir.join(file_name);
    if direct.exists() {
        return Some(direct);
    }
    let rd = std::fs::read_dir(dir).ok()?;
    let want_nfc = normalize_nfc(file_name);
    let mut ci_fallback: Option<PathBuf> = None;
    for entry in rd.flatten().take(max_entries) {
        let os_name = entry.file_name();
        let entry_lossy = os_name.to_string_lossy();
        let entry_nfc = normalize_nfc(&entry_lossy);
        if entry_nfc == want_nfc {
            return Some(entry.path());
        }
        if ci_fallback.is_none() && eq_nfc_case_insensitive(&entry_nfc, &want_nfc) {
            ci_fallback = Some(entry.path());
        }
    }
    ci_fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_and_precomposed_nfc_borrow_without_allocation() {
        let ascii = "C:/Work/2026_Report/Summary_Q4.xlsx";
        match normalize_nfc(ascii) {
            Cow::Borrowed(b) => assert!(std::ptr::eq(b.as_ptr(), ascii.as_ptr())),
            Cow::Owned(_) => panic!("ASCII path must borrow without allocation"),
        }

        let cjk_nfc = "/Users/chronicat/Documents/2026财务汇总_レポート_が_Café.xlsx";
        match normalize_nfc(cjk_nfc) {
            Cow::Borrowed(b) => assert!(std::ptr::eq(b.as_ptr(), cjk_nfc.as_ptr())),
            Cow::Owned(_) => panic!("already-NFC Unicode path must borrow without allocation"),
        }

        let p = Path::new(cjk_nfc);
        assert!(matches!(normalize_path_nfc(p), Cow::Borrowed(_)));
    }

    #[test]
    fn macos_nfd_japanese_latin_and_hangul_normalize_to_identical_nfc() {
        // 日语浊音 `が` (U+304B U+3099 -> U+304C) 与半浊音 `ぽ` (U+307B U+309A -> U+307D)
        let jp_nfc = "月次レポート_が_ぽ_2026.xlsx";
        let jp_nfd = "月次レホ\u{309A}ート_か\u{3099}_ほ\u{309A}_2026.xlsx";
        assert_ne!(jp_nfc, jp_nfd);
        assert_eq!(normalize_nfc(jp_nfd), jp_nfc);
        assert_eq!(normalize_nfd_owned(jp_nfc), jp_nfd);
        assert!(eq_nfc(jp_nfc, jp_nfd));

        // 拉丁重音字母 `é` (U+0065 U+0301 -> U+00E9) + 大小写不敏感比对
        let latin_nfc = "Café_Résumé_2026.xlsx";
        let latin_nfd_upper = "CAFE\u{0301}_RE\u{0301}SUME\u{0301}_2026.XLSX";
        assert_eq!(
            normalize_nfc("Cafe\u{0301}_Re\u{0301}sume\u{0301}_2026.xlsx"),
            latin_nfc
        );
        assert!(eq_nfc_case_insensitive(latin_nfc, latin_nfd_upper));

        // 韩语谚文分解 Jamo -> 预组合音节 `한글` (U+D55C U+AE00)
        let kr_nfc = "한글_보고서.xlsx";
        let kr_nfd = normalize_nfd_owned(kr_nfc);
        assert_ne!(kr_nfc, kr_nfd);
        assert_eq!(normalize_nfc(&kr_nfd), kr_nfc);
        assert!(eq_nfc_case_insensitive(kr_nfc, &kr_nfd));
    }

    #[test]
    fn path_and_filename_helpers_normalize_nfd_components() {
        let raw_path = Path::new("/Volumes/SharedNAS/財務部/売上_か\u{3099}いひ\u{3099}.xlsx");
        assert_eq!(
            file_name_lossy_nfc(raw_path).as_deref(),
            Some("売上_がいび.xlsx")
        );
        assert_eq!(
            file_stem_lossy_nfc(raw_path).as_deref(),
            Some("売上_がいび")
        );
        let norm_p = normalize_path_nfc(raw_path);
        assert_eq!(
            norm_p.as_ref(),
            Path::new("/Volumes/SharedNAS/財務部/売上_がいび.xlsx")
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_unix_os_str_is_preserved_without_lossy_corruption() {
        use std::os::unix::ffi::OsStrExt;
        let raw_bytes = b"report_\xff\xfe_raw.xlsx";
        let os = OsStr::from_bytes(raw_bytes);
        match normalize_os_str_nfc(os) {
            Cow::Borrowed(b) => assert_eq!(b.as_bytes(), raw_bytes),
            Cow::Owned(_) => panic!("non-UTF-8 OsStr must be borrowed verbatim"),
        }
    }

    #[test]
    fn invariant_caseless_anchor_excludes_decomposable_kana_and_hangul() {
        assert!(is_nfc_nfd_invariant_caseless_char('月'));
        assert!(is_nfc_nfd_invariant_caseless_char('レ'));
        assert!(is_nfc_nfd_invariant_caseless_char('ー'));
        assert!(is_nfc_nfd_invariant_caseless_char('か'));
        assert!(!is_nfc_nfd_invariant_caseless_char('が'));
        assert!(!is_nfc_nfd_invariant_caseless_char('ぽ'));
        assert!(!is_nfc_nfd_invariant_caseless_char('\u{3099}'));
        assert!(!is_nfc_nfd_invariant_caseless_char('한'));
        assert!(!is_nfc_nfd_invariant_caseless_char('A'));
    }

    #[test]
    fn resolve_child_in_dir_nfc_matches_nfd_and_case_variants() {
        let dir = tempfile::tempdir().unwrap();
        let nfd_name = "予算_か\u{3099}_Cafe\u{0301}.xlsx";
        let disk_file = dir.path().join(nfd_name);
        std::fs::write(&disk_file, b"ok").unwrap();

        let found_nfc = resolve_child_in_dir_nfc(dir.path(), "予算_が_Café.xlsx", 64)
            .expect("NFC query must resolve NFD disk entry");
        assert!(found_nfc.exists());

        let found_ci = resolve_child_in_dir_nfc(dir.path(), "予算_が_CAFÉ.XLSX", 64)
            .expect("case-different NFC query must resolve NFD disk entry");
        assert!(found_ci.exists());
    }
}
