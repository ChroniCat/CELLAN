//! 工作表保护：SHA-512（Excel 2013+）与旧的 16 位口令哈希。
//!
//! Excel 365 写的是 `<sheetProtection algorithmName="SHA-512" hashValue=".."
//! saltValue=".." spinCount="100000" sheet="1"/>`。哈希算法（实测对齐）：
//!   H0 = SHA512(salt || UTF-16LE(password))
//!   Hi = SHA512(H(i-1) || LE32(i))，i = 0..spinCount-1
//!   hashValue = H(spinCount-1)
//! 旧文件只有 `password="XXXX"`（16 位哈希的十六进制）。

use base64::Engine;
use sha2::{Digest, Sha512};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SheetProtection {
    /// "SHA-512" 或空（旧格式）
    pub algorithm: String,
    /// base64 的 hashValue（SHA-512 模式）
    pub hash: String,
    /// base64 的 saltValue
    pub salt: String,
    pub spin: u32,
    /// 旧格式的 16 位哈希
    pub legacy: Option<u16>,
    pub sheet: bool,
    pub objects: bool,
    pub scenarios: bool,
    /// 受保护时允许的操作（Excel「保护工作表」对话框里那组勾选）
    pub perms: ProtPerms,
}

/// 受保护工作表上允许哪些操作，对应 `sheetProtection` 的布尔属性（true = 允许）。
///
/// OOXML 里这些属性缺省是 **0 = 禁止**，Excel 也只写「允许」的那几个；
/// 所以解析时缺省一律 false，写回时显式写 0/1，避免重开后被别的软件按缺省值放宽。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProtPerms {
    pub select_locked: bool,
    pub select_unlocked: bool,
    pub format_cells: bool,
    pub format_columns: bool,
    pub format_rows: bool,
    pub insert_columns: bool,
    pub insert_rows: bool,
    pub delete_columns: bool,
    pub delete_rows: bool,
    pub insert_links: bool,
    pub sort: bool,
    pub auto_filter: bool,
    pub pivot_tables: bool,
    pub edit_objects: bool,
    pub edit_scenarios: bool,
}

impl Default for ProtPerms {
    fn default() -> Self {
        Self {
            select_locked: false,
            select_unlocked: false,
            format_cells: false,
            format_columns: false,
            format_rows: false,
            insert_columns: false,
            insert_rows: false,
            delete_columns: false,
            delete_rows: false,
            insert_links: false,
            sort: false,
            auto_filter: false,
            pivot_tables: false,
            edit_objects: false,
            edit_scenarios: false,
        }
    }
}

impl ProtPerms {
    /// Excel「保护工作表」默认勾选：允许选择锁定/未锁定单元格，其余全禁。
    pub const fn select_only() -> Self {
        Self {
            select_locked: true,
            select_unlocked: true,
            format_cells: false,
            format_columns: false,
            format_rows: false,
            insert_columns: false,
            insert_rows: false,
            delete_columns: false,
            delete_rows: false,
            insert_links: false,
            sort: false,
            auto_filter: false,
            pivot_tables: false,
            edit_objects: false,
            edit_scenarios: false,
        }
    }

    pub fn get(&self, op: ProtOp) -> bool {
        match op {
            ProtOp::SelectLockedCells => self.select_locked,
            ProtOp::SelectUnlockedCells => self.select_unlocked,
            ProtOp::FormatCells => self.format_cells,
            ProtOp::FormatColumns => self.format_columns,
            ProtOp::FormatRows => self.format_rows,
            ProtOp::InsertColumns => self.insert_columns,
            ProtOp::InsertRows => self.insert_rows,
            ProtOp::DeleteColumns => self.delete_columns,
            ProtOp::DeleteRows => self.delete_rows,
            ProtOp::InsertHyperlinks => self.insert_links,
            ProtOp::Sort => self.sort,
            ProtOp::AutoFilter => self.auto_filter,
            ProtOp::PivotTables => self.pivot_tables,
            ProtOp::EditObjects => self.edit_objects,
            ProtOp::EditScenarios => self.edit_scenarios,
        }
    }

    /// Excel 实测写法（`AllowFormattingCells:=True` → `<sheetProtection sheet="1" formatCells="0"/>`）：
    /// 这些属性的值是「保护开关」——`0` 表示允许，整条缺失表示禁止；默认值就是禁止，
    /// 所以只写允许的那几条，和 Excel 保存出来的 XML 一字不差。
    fn to_attrs(&self) -> String {
        let mut s = String::new();
        let allows = [
            ("formatCells", self.format_cells),
            ("formatColumns", self.format_columns),
            ("formatRows", self.format_rows),
            ("insertColumns", self.insert_columns),
            ("insertRows", self.insert_rows),
            ("deleteColumns", self.delete_columns),
            ("deleteRows", self.delete_rows),
            ("insertHyperlinks", self.insert_links),
            ("sort", self.sort),
            ("autoFilter", self.auto_filter),
            ("pivotTables", self.pivot_tables),
        ];
        for (name, on) in allows {
            if on {
                s.push_str(&format!(" {name}=\"0\""));
            }
        }
        // 选择单元格默认是允许的，所以「禁止选择」才需要显式写 1
        if !self.select_locked {
            s.push_str(" selectLockedCells=\"1\"");
        }
        if !self.select_unlocked {
            s.push_str(" selectUnlockedCells=\"1\"");
        }
        s
    }
}

/// 受保护表上的一次操作（用来查权限，不参与序列化）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtOp {
    SelectLockedCells,
    SelectUnlockedCells,
    FormatCells,
    FormatColumns,
    FormatRows,
    InsertColumns,
    InsertRows,
    DeleteColumns,
    DeleteRows,
    InsertHyperlinks,
    Sort,
    AutoFilter,
    PivotTables,
    EditObjects,
    EditScenarios,
}

impl Default for SheetProtection {
    /// 「存在保护」的默认值：打开保护、按 Excel 对话框默认只允许选择单元格。
    /// `sheet` 显式给 true——模型里 `Some(protection)` 就代表这张表是受保护的，
    /// 写成 sheet="0" 会让别的软件和本项目的解析都当成未保护。
    fn default() -> Self {
        Self {
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: None,
            sheet: true,
            objects: true,
            scenarios: true,
            perms: ProtPerms::select_only(),
        }
    }
}

impl SheetProtection {
    /// 用密码生成一份新的保护（SHA-512，随机盐）；空密码返回无口令默认保护。
    pub fn new_with_password(pw: &str) -> Self {
        if pw.is_empty() {
            return Self::default();
        }
        let salt = random_salt();
        let spin = 100_000u32;
        let hash = hash_password(pw, &salt, spin);
        Self {
            algorithm: "SHA-512".into(),
            hash: base64::engine::general_purpose::STANDARD.encode(hash),
            salt: base64::engine::general_purpose::STANDARD.encode(salt),
            spin,
            legacy: None,
            sheet: true,
            objects: true,
            scenarios: true,
            perms: ProtPerms::select_only(),
        }
    }

    /// 这项操作是否被允许（非受保护表由调用方直接放行，不走这里）。
    pub fn can(&self, op: ProtOp) -> bool {
        self.perms.get(op)
    }

    pub fn has_password(&self) -> bool {
        !self.algorithm.is_empty()
            || !self.hash.is_empty()
            || !self.salt.is_empty()
            || self.legacy.is_some()
    }

    pub fn verify(&self, pw: &str) -> bool {
        verify_attributes(pw, &self.algorithm, &self.hash, &self.salt, self.spin, self.legacy)
    }

    pub fn to_xml(&self) -> String {
        let mut attrs = String::new();
        if !self.algorithm.is_empty() || !self.hash.is_empty() || !self.salt.is_empty() {
            attrs.push_str(&format!(
                " algorithmName=\"{}\" hashValue=\"{}\" saltValue=\"{}\" spinCount=\"{}\"",
                crate::model::xml_escape(&self.algorithm), crate::model::xml_escape(&self.hash), crate::model::xml_escape(&self.salt), self.spin
            ));
        } else if let Some(h) = self.legacy {
            attrs.push_str(&format!(" password=\"{:04X}\"", h));
        }
        attrs.push_str(&format!(
            " sheet=\"{}\" objects=\"{}\" scenarios=\"{}\"",
            self.sheet as u8, self.objects as u8, self.scenarios as u8
        ));
        attrs.push_str(&self.perms.to_attrs());
        format!("<sheetProtection{attrs}/>")
    }
}

fn verify_attributes(pw: &str, algorithm: &str, hash: &str, salt: &str, spin: u32, legacy: Option<u16>) -> bool {
    if algorithm.is_empty() && hash.is_empty() && salt.is_empty() {
        return legacy.is_none_or(|h| legacy_hash(pw) == h);
    }
    let Ok(alg) = crate::crypto::HashAlg::from_name(algorithm) else { return false };
    let b64 = base64::engine::general_purpose::STANDARD;
    let (Ok(salt), Ok(expected)) = (b64.decode(salt), b64.decode(hash)) else { return false };
    if salt.is_empty() || expected.is_empty() || spin > 10_000_000 { return false; }
    let password: Vec<_> = pw.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut actual = alg.hash_slices(&[&salt, &password]);
    for round in 0..spin {
        actual = alg.hash_slices(&[&actual, &round.to_le_bytes()]);
    }
    actual == expected
}

pub fn hash_password(pw: &str, salt: &[u8], spin: u32) -> Vec<u8> {
    let mut h = Sha512::new();
    h.update(salt);
    for unit in pw.encode_utf16() {
        h.update(unit.to_le_bytes());
    }
    let mut cur = h.finalize().to_vec();
    for i in 0..spin {
        let mut d = Sha512::new();
        d.update(&cur);
        d.update(i.to_le_bytes());
        cur = d.finalize().to_vec();
    }
    cur
}

/// 旧格式（BIFF8 / 早期 xlsx）的 16 位哈希
pub fn legacy_hash(pw: &str) -> u16 {
    // Excel/BIFF8 口径（MS-OFFCRYPTO 的 worksheet verifier）：
    // 从最后一个字符往前，每步先循环左移一位再异或字符；最后再移一位，
    // 异或长度与 0xCE4B。s3cret → 0xDBFF、password → 0x83AF（Excel 文件实测）。
    let mut hash: u16 = 0;
    for ch in pw.chars().rev() {
        hash = ((hash >> 14) & 0x01) | ((hash << 1) & 0x7FFF);
        hash ^= ch as u16;
    }
    hash = ((hash >> 14) & 0x01) | ((hash << 1) & 0x7FFF);
    hash ^= pw.chars().count() as u16;
    hash ^= 0xCE4B;
    hash
}

fn random_salt() -> Vec<u8> {
    // 盐只要求唯一，不要求保密：时间 + 进程 + 地址搅一遍再 SHA-512
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let stack = &nanos as *const _ as usize;
    let mut d = Sha512::new();
    d.update(nanos.to_le_bytes());
    d.update(pid.to_le_bytes());
    d.update(stack.to_le_bytes());
    d.finalize()[..16].to_vec()
}

/// 从 `<sheetProtection .../>` 标签里解析
pub fn parse_tag(tag: &str) -> Option<SheetProtection> {
    let attr = |name: &str| -> Option<String> {
        let pat = format!("{name}=\"");
        let i = tag.find(&pat)? + pat.len();
        let rest = &tag[i..];
        let j = rest.find('"')?;
        Some(rest[..j].to_string())
    };
    let algorithm = attr("algorithmName").unwrap_or_default();
    let hash = attr("hashValue").unwrap_or_default();
    let salt = attr("saltValue").unwrap_or_default();
    let spin = attr("spinCount").and_then(|v| v.parse().ok()).unwrap_or(0);
    let legacy = attr("password").and_then(|v| u16::from_str_radix(v.trim(), 16).ok());
    // Per ECMA-376 Part 1 §18.3.1.85 (CT_SheetProtection), sheet / objects / scenarios
    // all default to false (0 = NOT protected) when omitted.
    let sheet = attr("sheet").map(|v| v == "1" || v == "true").unwrap_or(false);
    let objects = attr("objects").map(|v| v == "1" || v == "true").unwrap_or(false);
    let scenarios = attr("scenarios").map(|v| v == "1" || v == "true").unwrap_or(false);
    if !sheet && !objects && !scenarios && hash.is_empty() && legacy.is_none() {
        return None;
    }
    // 这些属性是「保护开关」：0/false = 允许，1/true = 禁止（Excel 只写允许的那几条）。
    let allowed = |name: &str| -> bool {
        matches!(attr(name).as_deref(), Some("0") | Some("false"))
    };
    let perms = ProtPerms {
        // 选择默认允许：只有显式 1 才是禁止
        select_locked: !matches!(attr("selectLockedCells").as_deref(), Some("1") | Some("true")),
        select_unlocked: !matches!(attr("selectUnlockedCells").as_deref(), Some("1") | Some("true")),
        format_cells: allowed("formatCells"),
        format_columns: allowed("formatColumns"),
        format_rows: allowed("formatRows"),
        insert_columns: allowed("insertColumns"),
        insert_rows: allowed("insertRows"),
        delete_columns: allowed("deleteColumns"),
        delete_rows: allowed("deleteRows"),
        insert_links: allowed("insertHyperlinks"),
        sort: allowed("sort"),
        auto_filter: allowed("autoFilter"),
        pivot_tables: allowed("pivotTables"),
        // objects=1 表示对象受保护 → 不能编辑对象；反之可以
        edit_objects: if attr("editObjects").is_some() { allowed("editObjects") } else { !objects },
        edit_scenarios: if attr("editScenarios").is_some() { allowed("editScenarios") } else { !scenarios },
    };
    Some(SheetProtection {
        algorithm,
        hash,
        salt,
        spin,
        legacy,
        sheet,
        objects,
        scenarios,
        perms,
    })
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// 工作簿结构保护（`xl/workbook.xml` 的 `<workbookProtection .../>`）
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WorkbookProtection {
    pub algorithm: String,
    pub hash: String,
    pub salt: String,
    pub spin: u32,
    pub legacy: Option<u16>,
    pub lock_structure: bool,
    pub lock_windows: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lock_revision: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub revisions_algorithm: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub revisions_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub revisions_salt: String,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub revisions_spin: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revisions_legacy: Option<u16>,
}

impl Default for WorkbookProtection {
    fn default() -> Self {
        Self {
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: None,
            lock_structure: true,
            lock_windows: false,
            lock_revision: false,
            revisions_algorithm: String::new(),
            revisions_hash: String::new(),
            revisions_salt: String::new(),
            revisions_spin: 0,
            revisions_legacy: None,
        }
    }
}

impl WorkbookProtection {
    pub fn new_with_password(pw: &str, lock_structure: bool, lock_windows: bool) -> Self {
        if pw.is_empty() {
            return Self {
                lock_structure,
                lock_windows,
                ..Default::default()
            };
        }
        let salt = random_salt();
        let spin = 100_000u32;
        let hash = hash_password(pw, &salt, spin);
        Self {
            algorithm: "SHA-512".into(),
            hash: base64::engine::general_purpose::STANDARD.encode(hash),
            salt: base64::engine::general_purpose::STANDARD.encode(salt),
            spin,
            legacy: None,
            lock_structure,
            lock_windows,
            ..Default::default()
        }
    }

    pub fn has_password(&self) -> bool {
        !self.algorithm.is_empty() || !self.hash.is_empty() || !self.salt.is_empty() || self.legacy.is_some()
    }

    pub fn has_revision_protection(&self) -> bool {
        self.lock_revision
            || !self.revisions_algorithm.is_empty()
            || !self.revisions_hash.is_empty()
            || !self.revisions_salt.is_empty()
            || self.revisions_legacy.is_some()
    }

    pub fn is_active(&self) -> bool {
        self.lock_structure
            || self.lock_windows
            || self.has_password()
            || self.has_revision_protection()
    }

    pub fn clear_workbook_password(&mut self) {
        self.algorithm.clear();
        self.hash.clear();
        self.salt.clear();
        self.spin = 0;
        self.legacy = None;
    }

    pub fn copy_revision_protection_from(&mut self, other: &Self) {
        self.lock_revision = other.lock_revision;
        self.revisions_algorithm = other.revisions_algorithm.clone();
        self.revisions_hash = other.revisions_hash.clone();
        self.revisions_salt = other.revisions_salt.clone();
        self.revisions_spin = other.revisions_spin;
        self.revisions_legacy = other.revisions_legacy;
    }

    pub fn verify(&self, pw: &str) -> bool {
        verify_attributes(pw, &self.algorithm, &self.hash, &self.salt, self.spin, self.legacy)
    }

    pub fn to_xml(&self) -> String {
        let mut attrs = String::new();
        if self.lock_structure {
            attrs.push_str(" lockStructure=\"1\"");
        }
        if self.lock_windows {
            attrs.push_str(" lockWindows=\"1\"");
        }
        if self.lock_revision {
            attrs.push_str(" lockRevision=\"1\"");
        }
        if !self.algorithm.is_empty() || !self.hash.is_empty() || !self.salt.is_empty() {
            attrs.push_str(&format!(
                " workbookAlgorithmName=\"{}\" workbookHashValue=\"{}\" workbookSaltValue=\"{}\" workbookSpinCount=\"{}\"",
                crate::model::xml_escape(&self.algorithm), crate::model::xml_escape(&self.hash), crate::model::xml_escape(&self.salt), self.spin
            ));
        } else if let Some(h) = self.legacy {
            attrs.push_str(&format!(" workbookPassword=\"{:04X}\"", h));
        }
        if !self.revisions_algorithm.is_empty()
            || !self.revisions_hash.is_empty()
            || !self.revisions_salt.is_empty()
        {
            attrs.push_str(&format!(
                " revisionsAlgorithmName=\"{}\" revisionsHashValue=\"{}\" revisionsSaltValue=\"{}\" revisionsSpinCount=\"{}\"",
                crate::model::xml_escape(&self.revisions_algorithm),
                crate::model::xml_escape(&self.revisions_hash),
                crate::model::xml_escape(&self.revisions_salt),
                self.revisions_spin
            ));
        } else if let Some(h) = self.revisions_legacy {
            attrs.push_str(&format!(" revisionsPassword=\"{:04X}\"", h));
        }
        format!("<workbookProtection{attrs}/>")
    }
}

/// 从 `workbook.xml` 解析 `<workbookProtection .../>`
pub fn parse_workbook_tag(xml: &str) -> Option<WorkbookProtection> {
    if !xml.contains("workbookProtection") { return None; }
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    let tag = if root.tag_name().name() == "workbookProtection" { root } else {
        root.children().find(|n| n.is_element() && n.tag_name().name() == "workbookProtection"
            && n.tag_name().namespace() == root.tag_name().namespace())?
    };
    let attr = |name: &str| tag.attribute(name).map(str::to_owned);
    let lock_structure = matches!(attr("lockStructure").as_deref(), Some("1") | Some("true"));
    let lock_windows = matches!(attr("lockWindows").as_deref(), Some("1") | Some("true"));
    let lock_revision = matches!(attr("lockRevision").as_deref(), Some("1") | Some("true"));
    let algorithm = attr("workbookAlgorithmName").unwrap_or_default();
    let hash = attr("workbookHashValue").unwrap_or_default();
    let salt = attr("workbookSaltValue").unwrap_or_default();
    let spin = attr("workbookSpinCount").and_then(|v| v.parse().ok()).unwrap_or(0);
    let legacy = attr("workbookPassword").and_then(|v| u16::from_str_radix(v.trim(), 16).ok());
    let revisions_algorithm = attr("revisionsAlgorithmName").unwrap_or_default();
    let revisions_hash = attr("revisionsHashValue").unwrap_or_default();
    let revisions_salt = attr("revisionsSaltValue").unwrap_or_default();
    let revisions_spin = attr("revisionsSpinCount").and_then(|v| v.parse().ok()).unwrap_or(0);
    let revisions_legacy = attr("revisionsPassword").and_then(|v| u16::from_str_radix(v.trim(), 16).ok());
    let has_workbook_password =
        !algorithm.is_empty() || !hash.is_empty() || !salt.is_empty() || legacy.is_some();
    let has_revision = lock_revision
        || !revisions_algorithm.is_empty()
        || !revisions_hash.is_empty()
        || !revisions_salt.is_empty()
        || revisions_legacy.is_some();
    if !lock_structure && !lock_windows && !has_workbook_password && !has_revision {
        return None;
    }
    Some(WorkbookProtection {
        algorithm,
        hash,
        salt,
        spin,
        legacy,
        lock_structure,
        lock_windows,
        lock_revision,
        revisions_algorithm,
        revisions_hash,
        revisions_salt,
        revisions_spin,
        revisions_legacy,
    })
}

/// 工作表允许用户编辑的区域（OOXML `<protectedRanges><protectedRange .../></protectedRanges>`）
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProtectedRange {
    pub title: String,
    /// Windows access-control descriptor. Resolve identities only in a supporting client.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub security_descriptor: String,
    pub sqref: Vec<(u32, u32, u32, u32)>,
    pub algorithm: String,
    pub hash: String,
    pub salt: String,
    pub spin: u32,
    pub legacy: Option<u16>,
}

impl ProtectedRange {
    /// Ordinary Gen6 requests use the title. Legacy duplicates also need the
    /// sheet and coordinates. Include neither the authorization nor its verifier.
    pub fn unlock_key(&self, ranges: &[Self], sheet_name: &str) -> String {
        if !self.title.starts_with('\u{1e}')
            && ranges.iter().filter(|r| r.title == self.title).take(2).count() == 1
        {
            return self.title.clone();
        }
        self.coordinate_unlock_key(sheet_name)
    }

    pub(crate) fn coordinate_unlock_key(&self, sheet: &str) -> String {
        format!(
            "\u{1e}{}:{}{}:{}{}",
            sheet.len(), sheet, self.title.len(), self.title, self.sqref_string()
        )
    }

    pub fn new(title: impl Into<String>, sqref: Vec<(u32, u32, u32, u32)>, password: &str) -> Self {
        let title = title.into();
        if password.is_empty() {
            return Self {
                title,
                security_descriptor: String::new(),
                sqref,
                algorithm: String::new(),
                hash: String::new(),
                salt: String::new(),
                spin: 0,
                legacy: None,
            };
        }
        let salt = random_salt();
        let spin = 100_000u32;
        let hash = hash_password(password, &salt, spin);
        Self {
            title,
            security_descriptor: String::new(),
            sqref,
            algorithm: "SHA-512".into(),
            hash: base64::engine::general_purpose::STANDARD.encode(hash),
            salt: base64::engine::general_purpose::STANDARD.encode(salt),
            spin,
            legacy: None,
        }
    }

    pub fn has_password(&self) -> bool {
        !self.security_descriptor.is_empty() || !self.algorithm.is_empty() || !self.hash.is_empty() || !self.salt.is_empty() || self.legacy.is_some()
    }

    pub fn verify(&self, pw: &str) -> bool {
        if !self.security_descriptor.is_empty() && self.hash.is_empty() && self.legacy.is_none() { return false; }
        verify_attributes(pw, &self.algorithm, &self.hash, &self.salt, self.spin, self.legacy)
    }

    pub fn contains(&self, r: u32, c: u32) -> bool {
        self.sqref.iter().any(|&(r1, c1, r2, c2)| {
            let (ra, rb) = (r1.min(r2), r1.max(r2));
            let (ca, cb) = (c1.min(c2), c1.max(c2));
            r >= ra && r <= rb && c >= ca && c <= cb
        })
    }

    pub fn sqref_string(&self) -> String {
        self.sqref
            .iter()
            .map(|&(r1, c1, r2, c2)| {
                let (ra, rb) = (r1.min(r2), r1.max(r2));
                let (ca, cb) = (c1.min(c2), c1.max(c2));
                let a = crate::model::cell_name(ra, ca);
                if ra == rb && ca == cb {
                    a
                } else {
                    format!("{a}:{}", crate::model::cell_name(rb, cb))
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn to_xml(&self) -> String {
        let mut attrs = format!(
            " name=\"{}\" sqref=\"{}\"",
            crate::model::xml_escape(&self.title),
            self.sqref_string()
        );
        if !self.algorithm.is_empty() || !self.hash.is_empty() || !self.salt.is_empty() {
            attrs.push_str(&format!(
                " algorithmName=\"{}\" hashValue=\"{}\" saltValue=\"{}\" spinCount=\"{}\"",
                crate::model::xml_escape(&self.algorithm), crate::model::xml_escape(&self.hash), crate::model::xml_escape(&self.salt), self.spin
            ));
        } else if let Some(h) = self.legacy {
            attrs.push_str(&format!(" password=\"{:04X}\"", h));
        }
        if !self.security_descriptor.is_empty() {
            attrs.push_str(&format!(r#" securityDescriptor="{}""#,crate::model::xml_escape(&self.security_descriptor)));
        }
        format!("<protectedRange{attrs}/>")
    }
}

pub fn parse_protected_range_tag(tag: &str) -> Option<ProtectedRange> {
    let attr = |name: &str| -> Option<String> {
        let pat = format!("{name}=\"");
        let i = tag.find(&pat)? + pat.len();
        let rest = &tag[i..];
        let j = rest.find('"')?;
        Some(crate::model::xml_unescape(&rest[..j]))
    };
    let title = attr("name").unwrap_or_default();
    let sqref_raw = attr("sqref")?;
    let mut sqref = Vec::new();
    for part in sqref_raw.split_whitespace() {
        if let Some(rect) = crate::merges::parse_range(part) {
            sqref.push(rect);
        } else if let Some((r, c)) = crate::merges::parse_cell(part) {
            sqref.push((r, c, r, c));
        }
    }
    if sqref.is_empty() {
        return None;
    }
    let algorithm = attr("algorithmName").unwrap_or_default();
    let hash = attr("hashValue").unwrap_or_default();
    let salt = attr("saltValue").unwrap_or_default();
    let spin = attr("spinCount").and_then(|v| v.parse().ok()).unwrap_or(0);
    let legacy = attr("password").and_then(|v| u16::from_str_radix(v.trim(), 16).ok());
    Some(ProtectedRange {
        title,
        security_descriptor: attr("securityDescriptor").unwrap_or_default(),
        sqref,
        algorithm,
        hash,
        salt,
        spin,
        legacy,
    })
}

pub fn protected_ranges_to_xml(ranges: &[ProtectedRange]) -> String {
    if ranges.is_empty() {
        return String::new();
    }
    let mut s = String::from("<protectedRanges>");
    for r in ranges {
        if !r.sqref.is_empty() {
            s.push_str(&r.to_xml());
        }
    }
    s.push_str("</protectedRanges>");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha512_matches_excel_reference() {
        // 由 Excel 365 生成：密码 "test"，spinCount 100000
        let salt = base64::engine::general_purpose::STANDARD
            .decode("iSCmYeo9C/KCvdr/wWS9VA==")
            .unwrap();
        let want = base64::engine::general_purpose::STANDARD
            .decode("a8QwQr9Et7Bm+zSa+DePDv+zB8WnNaBU3WjBhu7km7s80y42RP7cR7bWsHWoh+wAz7pfvpzjym3mjpzHOBX6bg==")
            .unwrap();
        assert_eq!(hash_password("test", &salt, 100000), want);
    }

    /// C15：15 个权限位必须原样往返（Excel 只写「允许」的属性，缺省=禁止）
    #[test]
    fn permission_flags_round_trip() {
        // Excel 实测：允许的项写 "0"，禁止的项整条不写
        let tag = "<sheetProtection algorithmName=\"{}\" hashValue=\"h\" saltValue=\"s\" spinCount=\"100000\" sheet=\"1\" objects=\"0\" scenarios=\"1\" selectLockedCells=\"1\" formatCells=\"0\" insertRows=\"0\" deleteRows=\"0\" sort=\"0\" autoFilter=\"0\"/>";
        let p = parse_tag(tag).expect("应解析出保护");
        assert!(!p.perms.select_locked, "selectLockedCells=1 表示禁止选择锁定格");
        assert!(p.perms.select_unlocked, "缺省允许选择未锁定格");
        assert!(p.perms.format_cells);
        assert!(!p.perms.format_columns, "缺省不允许设置列格式");
        assert!(p.perms.insert_rows && p.perms.delete_rows && p.perms.sort && p.perms.auto_filter);
        assert!(!p.perms.insert_columns);
        assert!(p.perms.edit_objects, "objects=0 → 可编辑对象");
        assert!(!p.perms.edit_scenarios, "scenarios=1 → 方案受保护");

        let again = parse_tag(&p.to_xml()).expect("写回后应能再解析");
        assert_eq!(again.perms, p.perms, "权限位往返不能丢");
        assert_eq!(again.objects, p.objects);
        assert_eq!(again.scenarios, p.scenarios);
        assert_eq!(again.hash, p.hash);
    }

    /// 保护对话框默认值：只允许选择单元格
    #[test]
    fn default_protection_allows_only_selection() {
        let p = SheetProtection::new_with_password("");
        assert!(p.can(ProtOp::SelectLockedCells));
        assert!(p.can(ProtOp::SelectUnlockedCells));
        assert!(!p.can(ProtOp::FormatCells));
        assert!(!p.can(ProtOp::Sort));
        assert!(!p.can(ProtOp::InsertRows));
    }
    #[test]
    fn legacy_hash_matches_excel_vector() {
        // Excel 生成的受保护 .xls 里 PASSWORD 记录就是 0xFFDB。
        assert_eq!(legacy_hash("s3cret"), 0xDBFF);
        assert_eq!(legacy_hash(""), 0xCE4B);
    }

    #[test]
    fn protect_and_verify() {
        let p = SheetProtection::new_with_password("s3cret");
        assert!(p.verify("s3cret"));
        assert!(!p.verify("wrong"));
        let xml = p.to_xml();
        let parsed = parse_tag(&xml).expect("应能解析");
        assert!(parsed.verify("s3cret"));
        assert_eq!(parsed.algorithm, "SHA-512");
    }

    #[test]
    fn legacy_hash_is_stable() {
        // 同一口令两次结果一致，且长度异或参与
        assert_eq!(legacy_hash("abc"), legacy_hash("abc"));
        assert_ne!(legacy_hash("abc"), legacy_hash("abd"));
    }

    #[test]
    fn parse_tag_accepts_true_boolean_for_objects_and_scenarios() {
        let protected = parse_tag(
            r#"<sheetProtection sheet="true" objects="true" scenarios="true"/>"#,
        )
        .expect("should parse true booleans");
        assert!(protected.sheet);
        assert!(protected.objects);
        assert!(protected.scenarios);
        assert!(!protected.perms.edit_objects);
        assert!(!protected.perms.edit_scenarios);

        let allowed = parse_tag(
            r#"<sheetProtection sheet="1" objects="false" scenarios="0"/>"#,
        )
        .expect("should parse false/0 booleans");
        assert!(allowed.sheet);
        assert!(!allowed.objects);
        assert!(!allowed.scenarios);
        assert!(allowed.perms.edit_objects);
        assert!(allowed.perms.edit_scenarios);
    }

    /// C3: empty password produces passwordless default SheetProtection (`has_password() == false`).
    #[test]
    fn c3_empty_password_produces_passwordless_sheet_protection() {
        let p = SheetProtection::new_with_password("");
        assert_eq!(p, SheetProtection::default());
        assert!(!p.has_password());
        assert!(p.algorithm.is_empty() && p.hash.is_empty() && p.salt.is_empty());
        assert_eq!(p.spin, 0);
        assert_eq!(p.legacy, None);
        assert!(p.verify(""));
        let xml = p.to_xml();
        assert!(!xml.contains("algorithmName"));
        assert!(!xml.contains("hashValue"));
        assert!(!xml.contains("password="));

        // Externally authored legacy empty-string hash (0xCE4B) still reports has_password()
        // and verifies empty string while rejecting non-empty passwords.
        let ext_legacy = parse_tag(r#"<sheetProtection sheet="1" password="CE4B"/>"#)
            .expect("legacy empty-string hash should parse");
        assert!(ext_legacy.has_password());
        assert!(ext_legacy.verify(""));
        assert!(!ext_legacy.verify("wrong"));
    }

    /// H9: ECMA-376 §18.3.1.85 defaults sheet/objects/scenarios to false (unprotected).
    #[test]
    fn h9_parse_tag_defaults_sheet_objects_scenarios_to_false() {
        let sheet_only = parse_tag(r#"<sheetProtection sheet="1"/>"#)
            .expect("sheet=1 must parse");
        assert!(sheet_only.sheet);
        assert!(!sheet_only.objects, "omitted objects defaults to false");
        assert!(!sheet_only.scenarios, "omitted scenarios defaults to false");
        assert!(sheet_only.perms.edit_objects, "objects=0 allows editing objects");
        assert!(sheet_only.perms.edit_scenarios, "scenarios=0 allows editing scenarios");

        let objects_only = parse_tag(r#"<sheetProtection sheet="0" objects="1"/>"#)
            .expect("objects-only protection must not be dropped");
        assert!(!objects_only.sheet);
        assert!(objects_only.objects);
        assert!(!objects_only.scenarios);
        assert!(!objects_only.perms.edit_objects);
        assert!(objects_only.perms.edit_scenarios);

        let scenarios_only = parse_tag(r#"<sheetProtection scenarios="true"/>"#)
            .expect("scenarios-only protection must not be dropped");
        assert!(!scenarios_only.sheet);
        assert!(!scenarios_only.objects);
        assert!(scenarios_only.scenarios);
        assert!(scenarios_only.perms.edit_objects);
        assert!(!scenarios_only.perms.edit_scenarios);

        // Protecting only the objects leaves the cells free to edit in the opened workbook.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("objects_only.xlsx");
        crate::xlsx::save(&path, &crate::model::Workbook::new_blank()).unwrap();
        let part = "xl/worksheets/sheet1.xml";
        let xml = String::from_utf8(crate::fixups::read_part(&path, part).unwrap()).unwrap();
        for (tag, locked) in [
            (r#"<sheetProtection objects="1"/>"#, false),
            (r#"<sheetProtection sheet="1" objects="1"/>"#, true),
        ] {
            let end = if xml.contains("<sheetData/>") { "<sheetData/>" } else { "</sheetData>" };
            crate::patch::append_entry(&path, part, xml.replacen(end, &format!("{end}{tag}"), 1).as_bytes()).unwrap();
            let wb = crate::xlsx::load(&path).unwrap();
            assert_eq!(wb.sheets[0].protection.is_some(), locked, "{tag}");
        }

        assert!(parse_tag(r#"<sheetProtection/>"#).is_none());
        assert!(parse_tag(r#"<sheetProtection sheet="0"/>"#).is_none());
        assert!(parse_tag(r#"<sheetProtection sheet="0" objects="0" scenarios="0"/>"#).is_none());
    }

    /// M8: workbook revision protection round-trips through XML, JSON wire format,
    /// `patch::set_workbook_protection`, fresh `.xlsx` save, and delta `.xlsx` save (`fileSharing` edit).
    #[test]
    fn m8_workbook_revision_protection_roundtrips_xml_wire_fresh_and_delta_save() {
        // 1. Revision-only legacy protection
        let rev_legacy_xml = r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><workbookProtection lockRevision="1" revisionsPassword="ABCD"/></workbook>"#;
        let rev_legacy = parse_workbook_tag(rev_legacy_xml).expect("revision-only legacy must parse");
        assert!(!rev_legacy.lock_structure && !rev_legacy.lock_windows);
        assert!(rev_legacy.lock_revision);
        assert_eq!(rev_legacy.revisions_legacy, Some(0xABCD));
        assert!(rev_legacy.has_revision_protection());
        assert!(rev_legacy.is_active());
        assert!(!rev_legacy.has_password());
        assert_eq!(parse_workbook_tag(&rev_legacy.to_xml()), Some(rev_legacy.clone()));

        // 2. Revision-only modern SHA-512 protection
        let rev_sha_xml = r#"<workbookProtection lockRevision="1" revisionsAlgorithmName="SHA-512" revisionsHashValue="aGFzaA==" revisionsSaltValue="c2FsdA==" revisionsSpinCount="100000"/>"#;
        let rev_sha = parse_workbook_tag(rev_sha_xml).expect("revision-only SHA-512 must parse");
        assert!(rev_sha.lock_revision);
        assert_eq!(rev_sha.revisions_algorithm, "SHA-512");
        assert_eq!(rev_sha.revisions_hash, "aGFzaA==");
        assert_eq!(rev_sha.revisions_salt, "c2FsdA==");
        assert_eq!(rev_sha.revisions_spin, 100_000);
        assert_eq!(rev_sha.revisions_legacy, None);
        assert_eq!(parse_workbook_tag(&rev_sha.to_xml()), Some(rev_sha.clone()));

        // 3. Empty <workbookProtection/> still returns None
        assert!(parse_workbook_tag(r#"<workbookProtection/>"#).is_none());
        assert!(parse_workbook_tag(r#"<workbookProtection lockStructure="0" lockWindows="0" lockRevision="0"/>"#).is_none());

        // 4. Serde JSON wire compatibility:
        //    - Legacy payload without revision fields deserializes cleanly.
        //    - Default WorkbookProtection omits all 6 revision fields on serialize.
        //    - Revision-protected WorkbookProtection round-trips identically.
        let legacy_wire = r#"{"algorithm":"","hash":"","salt":"","spin":0,"legacy":null,"lock_structure":true,"lock_windows":false}"#;
        let decoded_legacy: WorkbookProtection = serde_json::from_str(legacy_wire).unwrap();
        assert_eq!(decoded_legacy, WorkbookProtection::default());
        let default_json = serde_json::to_string(&WorkbookProtection::default()).unwrap();
        assert!(!default_json.contains("lock_revision"));
        assert!(!default_json.contains("revisions_"));
        let rev_json = serde_json::to_string(&rev_sha).unwrap();
        assert_eq!(serde_json::from_str::<WorkbookProtection>(&rev_json).unwrap(), rev_sha);

        // 5. patch::set_workbook_protection preserves revision attributes and omits inactive tags.
        let patched = crate::patch::set_workbook_protection(
            r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><workbookPr/><sheets/></workbook>"#,
            Some(&rev_sha),
        );
        assert_eq!(parse_workbook_tag(&patched), Some(rev_sha.clone()));
        let inactive = WorkbookProtection {
            lock_structure: false,
            lock_windows: false,
            ..Default::default()
        };
        assert!(!inactive.is_active());
        let stripped = crate::patch::set_workbook_protection(&patched, Some(&inactive));
        assert!(!stripped.contains("workbookProtection"));

        // 6. End-to-end .xlsx fresh save + delta save (fileSharing edit triggering apply_workbook_protection).
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join("rev-fresh.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.protection = Some(rev_sha.clone());
        wb.protection_dirty = true;
        crate::xlsx::save_atomic(&fresh_path, &wb).unwrap();

        let mut loaded = crate::xlsx::load(&fresh_path).unwrap();
        assert_eq!(loaded.protection, Some(rev_sha.clone()), "fresh save must preserve revision protection");

        // Trigger delta save modifying only fileSharing (`protection_dirty = true`, calls `apply_workbook_protection`)
        loaded.file_sharing = Some(crate::file_sharing::FileSharing::with_sha512_password(
            true,
            "Reviewer".into(),
            "mod-pw",
        ));
        loaded.protection_dirty = true;
        loaded.dirty = true;
        crate::xlsx::save_atomic(&fresh_path, &loaded).unwrap();

        let after_delta = crate::xlsx::load(&fresh_path).unwrap();
        assert_eq!(
            after_delta.protection,
            Some(rev_sha),
            "delta save with fileSharing edit must preserve workbook revision protection"
        );
        assert!(
            after_delta
                .file_sharing
                .as_ref()
                .is_some_and(|f| f.read_only_recommended && f.verify_password("mod-pw")),
            "fileSharing update must also persist alongside revision protection"
        );
    }
}
