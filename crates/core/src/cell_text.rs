use crate::biff_text::BiffText;
use std::{
    borrow::Cow,
    fmt,
    hash::{Hash, Hasher},
    ops::Deref,
    sync::Arc,
};

/// Spreadsheet strings are sequences of UTF-16 code units. Most can use the
/// existing shared UTF-8 storage directly. Legacy MID and REPLACE may also
/// return an unpaired surrogate, which must survive cell references and XLSX.
#[derive(Clone, Debug)]
pub struct CellText(Repr);

#[derive(Clone, Debug)]
enum Repr {
    Unicode(Arc<str>),
    Unpaired(Arc<Unpaired>),
    Biff(Arc<AnnotatedText>),
}

#[derive(Debug)]
struct AnnotatedText {
    display: Arc<str>,
    source: Arc<BiffText>,
}

// Formula and lookup equality depend on UTF-16 text. Storage identity also
// distinguishes source formatting and pronunciation attached to the literal.
impl PartialEq for CellText {
    fn eq(&self, other: &Self) -> bool {
        match (self.unpaired_units(), other.unpaired_units()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.as_ref() == other.as_ref(),
            _ => false,
        }
    }
}
impl Eq for CellText {}
impl Hash for CellText {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if let Some(units) = self.unpaired_units() {
            1u8.hash(state);
            units.hash(state);
        } else {
            0u8.hash(state);
            self.as_ref().hash(state);
        }
    }
}

#[derive(Debug, Eq, Hash, PartialEq)]
struct Unpaired {
    units: Box<[u16]>,
    display: Arc<str>,
}

impl CellText {
    pub(crate) fn with_biff_text(display: Arc<str>, source: Arc<BiffText>) -> Self {
        Self(Repr::Biff(Arc::new(AnnotatedText { display, source })))
    }

    pub(crate) fn biff_text(&self) -> Option<&BiffText> {
        match &self.0 {
            Repr::Biff(t) => Some(&t.source),
            _ => None,
        }
    }

    pub(crate) fn shares_storage(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Unicode(a), Repr::Unicode(b)) => Arc::ptr_eq(a, b),
            (Repr::Unpaired(a), Repr::Unpaired(b)) => Arc::ptr_eq(a, b),
            (Repr::Biff(a), Repr::Biff(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(crate) fn same_stored_value(&self, other: &Self) -> bool {
        self.shares_storage(other) || (self == other && self.biff_text() == other.biff_text())
    }

    pub fn from_utf16(units: Vec<u16>) -> Self {
        match String::from_utf16(&units) {
            Ok(text) => text.into(),
            Err(_) => Self(Repr::Unpaired(Arc::new(Unpaired {
                display: String::from_utf16_lossy(&units).into(),
                units: units.into_boxed_slice(),
            }))),
        }
    }

    pub fn unpaired_units(&self) -> Option<&[u16]> {
        match &self.0 {
            Repr::Unicode(_) | Repr::Biff(_) => None,
            Repr::Unpaired(text) => Some(&text.units),
        }
    }

    pub(crate) fn utf16(&self) -> Cow<'_, [u16]> {
        match self.unpaired_units() {
            Some(units) => Cow::Borrowed(units),
            None => Cow::Owned(self.encode_utf16().collect()),
        }
    }

    pub(crate) fn concat(&self, other: &Self) -> Self {
        if self.unpaired_units().is_some() || other.unpaired_units().is_some() {
            let mut units = self.utf16().into_owned();
            units.extend_from_slice(&other.utf16());
            return Self::from_utf16(units);
        }
        let mut result = String::with_capacity(self.len() + other.len());
        result.push_str(self);
        result.push_str(other);
        result.into()
    }
}

impl Deref for CellText {
    type Target = Arc<str>;

    fn deref(&self) -> &Self::Target {
        match &self.0 {
            Repr::Unicode(s) => s,
            Repr::Unpaired(s) => &s.display,
            Repr::Biff(s) => &s.display,
        }
    }
}

impl From<Arc<str>> for CellText {
    fn from(s: Arc<str>) -> Self {
        Self(Repr::Unicode(s))
    }
}

impl AsRef<str> for CellText {
    fn as_ref(&self) -> &str {
        self.deref().as_ref()
    }
}

impl Default for CellText {
    fn default() -> Self {
        crate::model::StringPool::empty_arc().into()
    }
}

impl From<&str> for CellText {
    fn from(s: &str) -> Self {
        Arc::<str>::from(s).into()
    }
}

impl From<String> for CellText {
    fn from(s: String) -> Self {
        Arc::<str>::from(s).into()
    }
}

impl fmt::Display for CellText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(f)
    }
}

#[derive(Default)]
pub(crate) struct CellTextBuffer {
    text: String,
    wide: Option<Vec<u16>>,
}

impl CellTextBuffer {
    pub fn push(&mut self, text: &CellText) {
        if let Some(new) = text.unpaired_units() {
            let wide = self
                .wide
                .get_or_insert_with(|| self.text.encode_utf16().collect());
            wide.extend_from_slice(new);
        } else if let Some(wide) = &mut self.wide {
            wide.extend(text.encode_utf16());
        } else {
            self.text.push_str(text);
        }
    }

    pub fn finish(self) -> CellText {
        match self.wide {
            Some(units) => CellText::from_utf16(units),
            None => self.text.into(),
        }
    }
}

impl serde::Serialize for CellText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.unpaired_units() {
            Some(units) => serde::Serialize::serialize(units, serializer),
            None => serializer.serialize_str(self),
        }
    }
}

impl<'de> serde::Deserialize<'de> for CellText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum WireText {
            Unicode(String),
            Utf16(Vec<u16>),
        }
        Ok(match WireText::deserialize(deserializer)? {
            WireText::Unicode(s) => s.into(),
            WireText::Utf16(units) => Self::from_utf16(units),
        })
    }
}
