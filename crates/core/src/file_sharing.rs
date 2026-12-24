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
