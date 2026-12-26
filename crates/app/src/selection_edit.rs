//! Pure selection commands. The host owns target resolution, admission and commit.
//! A command receives only the scalar it is allowed to transform.

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SelectionEdit {
    Uppercase,
    Lowercase,
    Multiply(f64),
    Divide(f64),
    NumberFormat { decimals: u8, thousands: bool },
}

pub(crate) enum EditError {
    Invalid(&'static str),
    Transaction(sheetcore::tx::TxError),
}

impl From<sheetcore::tx::TxError> for EditError {
    fn from(error: sheetcore::tx::TxError) -> Self {
        Self::Transaction(error)
    }
}

pub(crate) enum Edited {
    Cells(usize),
    /// Sent to the room, which reports the outcome itself.
    Sent(usize),
    /// Too many cells for one frame. The host reports when it is done.
    Started,
}

pub(crate) type EditResult = Result<Edited, EditError>;

pub(crate) trait SelectionEditHost {
    fn transform_plain_text(&mut self, label: &str, f: fn(&str) -> String) -> EditResult;
    fn transform_numbers(&mut self, label: &str, f: impl Fn(f64) -> f64 + Send + Sync + 'static) -> EditResult;
    fn format_numbers(&mut self, label: &str, format: &str) -> EditResult;
}

impl SelectionEdit {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Uppercase => "转换为大写",
            Self::Lowercase => "转换为小写",
            Self::Multiply(_) => "批量乘法",
            Self::Divide(_) => "批量除法",
            Self::NumberFormat { .. } => "统一数字格式",
        }
    }

    pub(crate) fn apply(self, host: &mut impl SelectionEditHost) -> EditResult {
        let label = self.label();
        match self {
            Self::Uppercase => host.transform_plain_text(label, str::to_uppercase),
            Self::Lowercase => host.transform_plain_text(label, str::to_lowercase),
            Self::Multiply(n) | Self::Divide(n) if !n.is_finite() => {
                Err(EditError::Invalid("请输入有限数值"))
            }
            Self::Divide(n) if n == 0.0 => Err(EditError::Invalid("除数不能为零")),
            Self::Multiply(n) => host.transform_numbers(label, move |v| v * n),
            Self::Divide(n) => host.transform_numbers(label, move |v| v / n),
            Self::NumberFormat { decimals, thousands } => {
                if decimals > 15 {
                    return Err(EditError::Invalid("小数位数应在 0 到 15 之间"));
                }
                let mut pattern = String::from(if thousands { "#,##0" } else { "0" });
                if decimals > 0 {
                    pattern.push('.');
                    pattern.push_str(&"0".repeat(usize::from(decimals)));
                }
                host.format_numbers(label, &pattern)
            }
        }
    }
}
