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

    /// Compare two optional `FileSharing` policies (ignoring local per-session `authorized`).
    pub fn same_option_policy(a: &Option<Self>, b: &Option<Self>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(fa), Some(fb)) => fa.same_policy(fb),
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

        let mut undo = UndoStack::new();
        let ro = FileSharing::new(true, "审计".into(), None);

        // 1. 设置建议只读 -> 走统一事务，标记 protection_dirty，阻止 .xls 原地保存
        let commit1 = WorkbookTx::execute(
            &mut wb,
            TxIntent::FileSharing {
                after: Some(ro.clone()),
            },
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(commit1);
        assert!(wb.file_sharing.as_ref().is_some_and(|f| f.read_only_recommended));
        assert!(wb.protection_dirty);
        assert!(
            crate::xlsx::save_atomic(&xls_path, &wb).is_err(),
            "修改 file_sharing 后 .xls 原地保存应被拒绝"
        );

        // 同策略重复提交返回 NoOp
        assert_eq!(
            WorkbookTx::preflight(
                &wb,
                &TxIntent::FileSharing {
                    after: Some(ro.clone())
                }
            ),
            Err(TxError::NoOp)
        );

        // 2. 通过弹窗主动撤销回 None（与 biff8_source_file_sharing 一致）-> 解毒 protection_dirty，原地 .xls 保存恢复成功
        let commit2 = WorkbookTx::execute(
            &mut wb,
            TxIntent::FileSharing { after: None },
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(commit2);
        assert!(wb.file_sharing.is_none());
        assert!(
            !wb.protection_dirty,
            "恢复到 BIFF8 基线策略后不得残留 protection_dirty 永久阻断保存"
        );
        assert!(crate::xlsx::will_preserve_biff8_container(&wb, &xls_path));
        crate::xlsx::save_atomic(&xls_path, &wb).unwrap();

        // 3. 单步 Undo/Redo 精确还原 file_sharing 与 protection_dirty
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&ro)));
        assert!(wb.protection_dirty);
        assert!(crate::xlsx::save_atomic(&xls_path, &wb).is_err());

        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.file_sharing.is_none());
        assert!(!wb.protection_dirty);
        crate::xlsx::save_atomic(&xls_path, &wb).unwrap();

        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&ro)));
        assert!(wb.protection_dirty);

        // 4. 在 .xlsx 上通过 TxIntent::FileSharing 设置与清除可完整往返保存
        let xlsx_path = dir.path().join("policy.xlsx");
        let mut xwb = Workbook::new_blank();
        crate::xlsx::save_atomic(&xlsx_path, &xwb).unwrap();
        xwb = crate::xlsx::load(&xlsx_path).unwrap();
        let mut xundo = UndoStack::new();
        let with_pw = FileSharing::with_sha512_password(true, "财务".into(), "mod123");
        let c1 = WorkbookTx::execute(
            &mut xwb,
            TxIntent::FileSharing {
                after: Some(with_pw.clone()),
            },
            (0, 0, 0),
        )
        .unwrap();
        xundo.push_tx(c1);
        assert!(xwb.protection_dirty);
        crate::xlsx::save_atomic(&xlsx_path, &xwb).unwrap();
        let loaded = crate::xlsx::load(&xlsx_path).unwrap();
        assert!(loaded.file_sharing.as_ref().is_some_and(|f| f.verify_password("mod123")));

        // 撤销恢复为无保护，重做恢复为带密码保护
        assert!(xundo.undo_workbook(&mut xwb, |_, _, _, _| true).is_some());
        assert!(xwb.file_sharing.is_none());
        assert!(!xwb.protection_dirty);
        assert!(xundo.redo_workbook(&mut xwb, |_, _, _, _| true).is_some());
        assert!(xwb.file_sharing.as_ref().is_some_and(|f| f.same_policy(&with_pw)));
        assert!(xwb.protection_dirty);
    }
}
