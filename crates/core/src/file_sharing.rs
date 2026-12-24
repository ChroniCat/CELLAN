use crate::protection::WorkbookProtection;

/// Write reservation is distinct from package encryption and sheet protection.
/// The authorization belongs to this open workbook and is never serialized.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FileSharing {
    pub read_only_recommended: bool,
    pub user_name: String,
    pub(crate) verifier: WorkbookProtection,
    #[serde(skip)]
    authorized: bool,
}

impl FileSharing {
    pub fn new(read_only_recommended: bool, user_name: String, legacy: Option<u16>) -> Self {
        Self {
            read_only_recommended,
            user_name,
            verifier: WorkbookProtection {
                legacy,
                lock_structure: false,
                ..Default::default()
            },
            authorized: false,
        }
    }

    pub fn with_sha512_password(
        read_only_recommended: bool,
        user_name: String,
        password: &str,
    ) -> Self {
        let verifier = WorkbookProtection::new_with_password(password, false, false);
        Self {
            read_only_recommended,
            user_name,
            verifier,
            authorized: true,
        }
    }

    pub fn has_password(&self) -> bool {
        self.verifier.has_password()
    }

    pub fn verify_password(&self, password: &str) -> bool {
        self.verifier.verify(password)
    }

    pub fn is_authorized(&self) -> bool {
        !self.verifier.has_password() || self.authorized
    }

    pub fn requires_password(&self) -> bool {
        self.verifier.has_password() && !self.authorized
    }

    pub fn authorize(&mut self, password: &str) -> bool {
        if !self.verifier.verify(password) {
            return false;
        }
        self.authorized = true;
        true
    }

    pub fn set_password(&mut self, password: &str) {
        self.verifier = WorkbookProtection::new_with_password(password, false, false);
        self.authorized = true;
    }

    pub fn clear_password(&mut self) {
        self.verifier = WorkbookProtection {
            lock_structure: false,
            ..Default::default()
        };
        self.authorized = true;
    }

    /// Compare only the persistent OOXML policy fields (ignoring local per-session `authorized`).
    pub fn same_policy(&self, other: &Self) -> bool {
        self.read_only_recommended == other.read_only_recommended
            && self.user_name == other.user_name
            && self.verifier == other.verifier
    }

    /// Compare two optional policies, ignoring the per-session `authorized` flag.
    pub fn same_option_policy(a: &Option<Self>, b: &Option<Self>) -> bool {
        Self::same_policy_opt(a.as_ref(), b.as_ref())
    }

    /// Compare two optional `FileSharing` values by persistent OOXML policy fields only.
    pub fn same_policy_opt(a: Option<&Self>, b: Option<&Self>) -> bool {
        match (a, b) {
            (Some(x), Some(y)) => x.same_policy(y),
            (None, None) => true,
            _ => false,
        }
    }

    pub fn is_valid(&self) -> bool {
        let max_short = crate::sync::MAX_SHORT_TEXT;
        self.user_name.len() <= max_short
            && self.verifier.algorithm.len() <= max_short
            && self.verifier.hash.len() <= max_short
            && self.verifier.salt.len() <= max_short
            && self.verifier.spin <= 10_000_000
    }

    pub(crate) fn parse(xml: &str) -> Option<Self> {
        if !xml.contains("fileSharing") {
            return None;
        }
        let doc = roxmltree::Document::parse(xml).ok()?;
        let root = doc.root_element();
        let tag = root.children().find(|n| {
            n.is_element()
                && n.tag_name().name() == "fileSharing"
                && n.tag_name().namespace() == root.tag_name().namespace()
        })?;
        let attr = |n: &str| tag.attribute(n).unwrap_or("");
        let mut sharing = Self::new(
            matches!(attr("readOnlyRecommended"), "1" | "true"),
            attr("userName").to_owned(),
            u16::from_str_radix(attr("reservationPassword"), 16).ok(),
        );
        sharing.verifier.algorithm = attr("algorithmName").to_owned();
        sharing.verifier.hash = attr("hashValue").to_owned();
        sharing.verifier.salt = attr("saltValue").to_owned();
        sharing.verifier.spin = attr("spinCount").parse().unwrap_or(0);
        Some(sharing)
    }

    pub(crate) fn to_xml(&self) -> String {
        let esc = crate::model::xml_escape;
        let mut s = format!(
            r#"<fileSharing readOnlyRecommended="{}" userName="{}""#,
            self.read_only_recommended as u8,
            esc(&self.user_name)
        );
        if !self.verifier.algorithm.is_empty()
            || !self.verifier.hash.is_empty()
            || !self.verifier.salt.is_empty()
        {
            s.push_str(&format!(
                r#" algorithmName="{}" hashValue="{}" saltValue="{}" spinCount="{}""#,
                esc(&self.verifier.algorithm),
                esc(&self.verifier.hash),
                esc(&self.verifier.salt),
                self.verifier.spin
            ));
        }
        if let Some(legacy) = self.verifier.legacy {
            s.push_str(&format!(r#" reservationPassword="{legacy:04X}""#));
        }
        s.push_str("/>");
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Workbook;
    use crate::tx::{TxError, TxIntent, WorkbookTx};
    use crate::undo::UndoStack;

    #[test]
    fn file_sharing_tx_undo_redo_and_biff8_revert_restores_in_place_save() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        let xls_path = dir.path().join("native.xls");
        std::fs::copy(&fixture, &xls_path).unwrap();

        let mut wb = crate::xlsx::load(&xls_path).unwrap();
        assert!(wb.biff8_source.is_some());
        assert!(wb.biff8_source_file_sharing.is_none());
        assert!(!wb.protection_dirty);
        assert!(!wb.file_sharing_dirty);

        let mut undo = UndoStack::new();
        let ro = FileSharing::new(true, "审计".into(), None);

        // 1. 设置建议只读 -> 走统一事务，仅置位 file_sharing_dirty（不污染 protection_dirty），阻止 .xls 原地保存
        let commit1 = WorkbookTx::execute(
            &mut wb,
            TxIntent::FileSharing {
                after: Some(Box::new(ro.clone())),
            },
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(commit1);
        assert!(wb.file_sharing.as_ref().is_some_and(|f| f.read_only_recommended));
        assert!(wb.file_sharing_dirty);
        assert!(!wb.protection_dirty, "file_sharing 变更不得污染 protection_dirty");
        assert!(
            crate::xlsx::save_atomic(&xls_path, &wb).is_err(),
            "修改 file_sharing 后 .xls 原地保存应被拒绝"
        );

        // 同策略重复提交返回 NoOp
        assert_eq!(
            WorkbookTx::preflight(
                &wb,
                &TxIntent::FileSharing {
                    after: Some(Box::new(ro.clone()))
                }
            ),
            Err(TxError::NoOp)
        );

        // 2. 通过弹窗主动撤销回 None（与 biff8_source_file_sharing 一致）-> 原地 .xls 保存恢复成功并清脏位
        let commit2 = WorkbookTx::execute(
            &mut wb,
            TxIntent::FileSharing { after: None },
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(commit2);
        assert!(wb.file_sharing.is_none());
        assert!(!wb.protection_dirty);
        assert!(crate::xlsx::will_preserve_biff8_container(&wb, &xls_path));
        let receipt_biff = crate::xlsx::save_atomic_with_receipt(&xls_path, &wb).unwrap();
        receipt_biff.adopt_document(&mut wb, &xls_path, true);
        assert!(!wb.file_sharing_dirty);

        // 3. 单步 Undo/Redo 精确还原 file_sharing 并置位 file_sharing_dirty，不污染 protection_dirty
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&ro)));
        assert!(wb.file_sharing_dirty);
        assert!(!wb.protection_dirty);
        assert!(crate::xlsx::save_atomic(&xls_path, &wb).is_err());

        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.file_sharing.is_none());
        assert!(!wb.protection_dirty);
        crate::xlsx::save_atomic(&xls_path, &wb).unwrap();

        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&ro)));
        assert!(wb.file_sharing_dirty);

        // 4. 在 .xlsx 上验证完整 Save -> Undo -> Save -> Reload -> Redo -> Save -> Reload 往返
        let xlsx_path = dir.path().join("policy.xlsx");
        let mut xwb = Workbook::new_blank();
        crate::xlsx::save_atomic(&xlsx_path, &xwb).unwrap();
        xwb = crate::xlsx::load(&xlsx_path).unwrap();
        let mut xundo = UndoStack::new();
        let with_pw = FileSharing::with_sha512_password(true, "财务".into(), "mod123");

        let c1 = WorkbookTx::execute(
            &mut xwb,
            TxIntent::FileSharing {
                after: Some(Box::new(with_pw.clone())),
            },
            (0, 0, 0),
        )
        .unwrap();
        xundo.push_tx(c1);
        assert!(xwb.file_sharing_dirty);
        assert!(!xwb.protection_dirty);

        // Save #1 + adopt_document：磁盘写入 <fileSharing>，内存清零 file_sharing_dirty
        let r1 = crate::xlsx::save_atomic_with_receipt(&xlsx_path, &xwb).unwrap();
        r1.adopt_document(&mut xwb, &xlsx_path, true);
        assert!(!xwb.file_sharing_dirty);
        let loaded1 = crate::xlsx::load(&xlsx_path).unwrap();
        assert!(
            loaded1
                .file_sharing
                .as_ref()
                .is_some_and(|f| f.verify_password("mod123"))
        );

        // Undo 后再 Save #2 + Reload：必须真正从磁盘剥离 <fileSharing>（绝不能因 dirty 未置位静默留存旧密码）
        assert!(xundo.undo_workbook(&mut xwb, |_, _, _, _| true).is_some());
        assert!(xwb.file_sharing.is_none());
        assert!(
            xwb.file_sharing_dirty,
            "Undo 后必须置位 file_sharing_dirty 以确保下次保存写回清除状态"
        );
        let r2 = crate::xlsx::save_atomic_with_receipt(&xlsx_path, &xwb).unwrap();
        r2.adopt_document(&mut xwb, &xlsx_path, true);
        assert!(!xwb.file_sharing_dirty);
        let loaded2 = crate::xlsx::load(&xlsx_path).unwrap();
        assert!(
            loaded2.file_sharing.is_none(),
            "Save -> Undo -> Save 重开后磁盘上不得残留旧 <fileSharing>"
        );

        // Redo 后再 Save #3 + Reload：磁盘恢复修改密码
        assert!(xundo.redo_workbook(&mut xwb, |_, _, _, _| true).is_some());
        assert!(xwb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&with_pw)));
        assert!(xwb.file_sharing_dirty);
        let r3 = crate::xlsx::save_atomic_with_receipt(&xlsx_path, &xwb).unwrap();
        r3.adopt_document(&mut xwb, &xlsx_path, true);
        assert!(!xwb.file_sharing_dirty);
        let loaded3 = crate::xlsx::load(&xlsx_path).unwrap();
        assert!(
            loaded3
                .file_sharing
                .as_ref()
                .is_some_and(|f| f.verify_password("mod123"))
        );

        // 5. 无关的 wb.protection_dirty = true 在 Undo / Redo FileSharing 后必须完好保留，绝不可被清零
        xwb.protection_dirty = true;
        assert!(xundo.undo_workbook(&mut xwb, |_, _, _, _| true).is_some());
        assert!(
            xwb.protection_dirty,
            "撤销 FileSharing 不得覆盖无关的 wb.protection_dirty"
        );
        assert!(xundo.redo_workbook(&mut xwb, |_, _, _, _| true).is_some());
        assert!(
            xwb.protection_dirty,
            "重做 FileSharing 不得覆盖无关的 wb.protection_dirty"
        );

        // 6. fresh_base 非直写路径（含超链接）：已有 wb.protection（protection_dirty = false）
        //    叠加 TxIntent::FileSharing（file_sharing_dirty = true）保存到全新路径时，
        //    必须同时写出 <workbookProtection> 和 <fileSharing>，不可静默丢失工作簿保护。
        let fresh_path = dir.path().join("fresh_prot_plus_sharing.xlsx");
        let mut fwb = Workbook::new_blank();
        fwb.sheets[0].set(
            0,
            0,
            crate::model::Cell {
                value: crate::model::Value::Text("link".into()),
                formula: None,
            },
        );
        fwb.sheets[0].hyperlinks.insert(
            (0, 0),
            crate::hyperlinks::Hyperlink {
                target: "https://example.com".into(),
                location: String::new(),
                tooltip: String::new(),
                external: true,
                span: (0, 0),
                attributes: Vec::new(),
            },
        );
        fwb.sheets[0].hyperlinks_dirty = true;
        fwb.protection = Some(crate::protection::WorkbookProtection::new_with_password(
            "wbprot", true, false,
        ));
        fwb.protection_dirty = false;
        let fresh_sharing = FileSharing::with_sha512_password(true, "审计".into(), "freshpw");
        let _commit_fresh = WorkbookTx::execute(
            &mut fwb,
            TxIntent::FileSharing {
                after: Some(Box::new(fresh_sharing.clone())),
            },
            (0, 0, 0),
        )
        .unwrap();
        assert!(fwb.file_sharing_dirty);
        assert!(!fwb.protection_dirty);
        crate::xlsx::save_atomic(&fresh_path, &fwb).unwrap();
        let reloaded_fresh = crate::xlsx::load(&fresh_path).unwrap();
        assert!(
            reloaded_fresh
                .protection
                .as_ref()
                .is_some_and(|p| p.lock_structure && p.verify("wbprot")),
            "fresh_base 保存时既有 <workbookProtection> 不得因 protection_dirty == false 而被跳过"
        );
        assert!(
            reloaded_fresh
                .file_sharing
                .as_ref()
                .is_some_and(|f| f.verify_password("freshpw") && f.read_only_recommended),
            "fresh_base 保存时 <fileSharing> 必须同时落盘"
        );
    }
}
