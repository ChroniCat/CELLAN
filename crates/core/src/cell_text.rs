use std::{borrow::Cow, fmt, ops::Deref, sync::Arc};

/// Spreadsheet strings are sequences of UTF-16 code units. Most can use the
/// existing shared UTF-8 storage directly. Legacy MID and REPLACE may also
/// return an unpaired surrogate, which must survive cell references and XLSX.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CellText(Repr);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Repr {
    Unicode(Arc<str>),
    Unpaired(Arc<Unpaired>),
}

#[derive(Debug, Eq, Hash, PartialEq)]
struct Unpaired {
    units: Box<[u16]>,
    display: Arc<str>,
}

impl CellText {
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
            Repr::Unicode(_) => None,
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
