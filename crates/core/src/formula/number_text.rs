//! Formatting rules used by DOLLAR, FIXED and the explicit RMB function.
use super::ErrKind;
use std::sync::LazyLock;

pub(super) struct Locale {
    pub symbol: String,
    decimal: String,
    thousands: String,
    groups: Vec<usize>,
    positive: usize,
    negative: usize,
    minus: String,
}

impl Locale {
    fn invariant(symbol: &str) -> Self {
        Self {
            symbol: symbol.into(),
            decimal: ".".into(),
            thousands: ",".into(),
            groups: vec![3, 0],
            positive: 0,
            negative: 1,
            minus: "-".into(),
        }
    }

    fn grouped(&self, integer: &str) -> String {
        let mut parts = Vec::new();
        let mut end = integer.len();
        let mut last = 0;
        for size in &self.groups {
            if *size == 0 {
                while last > 0 && end > last {
                    parts.push(&integer[end - last..end]);
                    end -= last;
                }
                break;
            }
            if end <= *size {
                break;
            }
            parts.push(&integer[end - size..end]);
            end -= size;
            last = *size;
        }
        parts.push(&integer[..end]);
        parts.reverse();
        parts.join(&self.thousands)
    }

    pub(super) fn suffix_symbol(&self) -> bool {
        matches!(self.positive, 1 | 3)
    }

    pub(super) fn ascii_decimal(&self) -> bool {
        self.decimal == "." && self.thousands != "."
    }

    pub(super) fn normalize<'a>(&self, text: &'a str) -> Option<std::borrow::Cow<'a, str>> {
        use std::borrow::Cow;
        if self.decimal == "." && self.thousands == "," && self.groups == [3, 0] {
            return Some(Cow::Borrowed(text));
        }
        let (mantissa, exponent) = text
            .find(['e', 'E'])
            .map_or((text, ""), |i| text.split_at(i));
        let (integer, fraction) = mantissa
            .split_once(&self.decimal)
            .map_or((mantissa, None), |(i, f)| (i, Some(f)));
        let mut normalized = String::new();
        if !self.thousands.is_empty() && integer.contains(&self.thousands) {
            if !exponent.is_empty() {
                return None;
            }
            normalized = integer.replace(&self.thousands, "");
            if !normalized.bytes().all(|b| b.is_ascii_digit())
                || self.grouped(&normalized) != integer
            {
                return None;
            }
        } else {
            if integer.contains([',', '.']) {
                return None;
            }
            normalized.push_str(integer);
        }
        if let Some(f) = fraction {
            if !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            normalized.push('.');
            normalized.push_str(f);
        }
        normalized.push_str(exponent);
        Some(Cow::Owned(normalized))
    }

    fn pattern(&self, negative: bool) -> &'static str {
        // Windows LOCALE_ICURRENCY and LOCALE_INEGCURR enumerate these layouts.
        const POS: [&str; 4] = ["$n", "n$", "$ n", "n $"];
        const NEG: [&str; 16] = [
            "($n)", "-$n", "$-n", "$n-", "(n$)", "-n$", "n-$", "n$-", "-n $", "-$ n", "n $-",
            "$ n-", "$ -n", "n- $", "($ n)", "(n $)",
        ];
        if negative {
            NEG.get(self.negative).copied().unwrap_or("-$n")
        } else {
            POS.get(self.positive).copied().unwrap_or("$n")
        }
    }

    fn affix(&self, pattern: &str) -> String {
        let mut out = String::new();
        for ch in pattern.chars() {
            match ch {
                '$' => out.push_str(&self.symbol),
                '-' => out.push_str(&self.minus),
                _ => out.push(ch),
            }
        }
        out
    }

    fn currency(&self, number: &str, negative: bool) -> String {
        let (prefix, suffix) = self.pattern(negative).split_once('n').unwrap();
        format!("{}{number}{}", self.affix(prefix), self.affix(suffix))
    }

    pub(super) fn negative_currency_body<'a>(&self, text: &'a str) -> Option<&'a str> {
        if self.symbol.is_empty() || !text.contains(&self.symbol) {
            return None;
        }
        let (prefix, suffix) = self.pattern(true).split_once('n')?;
        text.strip_prefix(&self.affix(prefix))?
            .strip_suffix(&self.affix(suffix))
    }
}

#[cfg(windows)]
fn system(monetary: bool) -> Locale {
    use windows_sys::Win32::Globalization::*;
    fn setting(kind: u32) -> Option<String> {
        let mut buf = [0u16; 128];
        let n =
            unsafe { GetLocaleInfoEx(std::ptr::null(), kind, buf.as_mut_ptr(), buf.len() as i32) };
        (n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize - 1]))
    }
    let mut locale = Locale::invariant("$");
    if let Some(s) = setting(LOCALE_SCURRENCY) {
        locale.symbol = s;
    }
    if let Some(s) = setting(if monetary {
        LOCALE_SMONDECIMALSEP
    } else {
        LOCALE_SDECIMAL
    }) {
        locale.decimal = s;
    }
    if let Some(s) = setting(if monetary {
        LOCALE_SMONTHOUSANDSEP
    } else {
        LOCALE_STHOUSAND
    }) {
        locale.thousands = s;
    }
    if let Some(s) = setting(if monetary {
        LOCALE_SMONGROUPING
    } else {
        LOCALE_SGROUPING
    }) {
        locale.groups = s.split(';').filter_map(|v| v.parse().ok()).collect();
    }
    if let Some(s) = setting(LOCALE_SNEGATIVESIGN) {
        locale.minus = s;
    }
    locale.positive = setting(LOCALE_ICURRENCY)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    locale.negative = setting(LOCALE_INEGCURR)
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    locale
}

#[cfg(not(windows))]
fn system(_monetary: bool) -> Locale {
    Locale::invariant("$")
}

pub(super) static CURRENCY: LazyLock<Locale> = LazyLock::new(|| system(true));
pub(super) static NUMBER: LazyLock<Locale> = LazyLock::new(|| system(false));
static RMB: LazyLock<Locale> = LazyLock::new(|| Locale::invariant("¥"));

// At the 15-significant-digit conversion, Excel formats exact decimal midpoints
// toward zero; rounding later at the requested decimal place is half away.
fn significant_digits(value: f64) -> (u64, i32) {
    fn parts(scientific: &str) -> (u64, i32) {
        let (mantissa, exponent) = scientific.split_once('e').unwrap();
        (
            mantissa.replace('.', "").parse().unwrap(),
            exponent.parse().unwrap(),
        )
    }
    let (digits, exponent) = parts(&format!("{value:.15e}"));
    if digits % 10 != 5 {
        return ((digits + 5) / 10, exponent);
    }

    // A midpoint for the quantum 10^q equals (2k+1) * 2^(q-1) * 5^q.
    // Check the exact IEEE significand, since printing an extra digit can
    // make a neighboring float look like a midpoint too.
    let bits = value.to_bits();
    let biased = (bits >> 52) as i32;
    let fraction = bits & ((1u64 << 52) - 1);
    let significand = if biased == 0 {
        fraction
    } else {
        fraction | (1u64 << 52)
    };
    let twos = significand.trailing_zeros();
    let q = exponent - 14;
    if biased.max(1) - 1023 - 52 + twos as i32 == q - 1
        && (q <= 0
            || 5u64
                .checked_pow(q as u32)
                .is_some_and(|f| (significand >> twos) % f == 0))
    {
        return (digits / 10, exponent);
    }
    parts(&format!("{value:.14e}"))
}

// Keeping the decimal point separate avoids both overflow and binary tails.
fn fixed_digits(value: f64, decimals: i32) -> (String, usize, bool) {
    let (coefficient, exponent) = significant_digits(value.abs());
    let power = exponent - 14 + decimals;
    let units = if power >= 0 {
        coefficient
    } else if power < -15 {
        0
    } else {
        let divisor = 10u64.pow((-power) as u32);
        (coefficient + divisor / 2) / divisor
    };
    let mut digits = units.to_string();
    if units != 0 {
        digits.extend(std::iter::repeat_n('0', power.max(0) as usize));
        digits.extend(std::iter::repeat_n('0', (-decimals).max(0) as usize));
    }
    let fraction = decimals.max(0) as usize;
    if digits.len() <= fraction {
        digits.insert_str(0, &"0".repeat(fraction + 1 - digits.len()));
    }
    let split = digits.len() - fraction;
    (digits, split, units != 0)
}

pub(super) fn format(
    name: &str,
    value: f64,
    decimals: i64,
    no_groups: bool,
) -> Result<String, ErrKind> {
    if !value.is_finite() || decimals > 127 {
        return Err(ErrKind::Value);
    }
    let decimals = decimals.max(-400) as i32;
    let (digits, split, nonzero) = fixed_digits(value, decimals);
    let locale = match name {
        "RMB" => &*RMB,
        "FIXED" => &*NUMBER,
        _ => &*CURRENCY,
    };
    let mut number = if no_groups {
        digits[..split].to_owned()
    } else {
        locale.grouped(&digits[..split])
    };
    if split < digits.len() {
        number.push_str(&locale.decimal);
        number.push_str(&digits[split..]);
    }
    let negative = value < 0.0 && (nonzero || (decimals >= 0 && name == "DOLLAR"));
    let out = if name == "FIXED" {
        if negative {
            number.insert_str(0, &locale.minus);
        }
        number
    } else {
        locale.currency(&number, negative)
    };
    if out.encode_utf16().count() > 255 {
        return Err(ErrKind::Value);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_text_rounds_in_decimal_and_bounds_output() {
        for (n, expected) in [
            (4_503_599_627_370_494.0, "¥4,503,599,627,370,490"),
            (4_503_599_627_370_495.0, "¥4,503,599,627,370,490"),
            (4_503_599_627_370_496.0, "¥4,503,599,627,370,500"),
        ] {
            assert_eq!(format("RMB", n, 0, false).unwrap(), expected);
        }
        assert_eq!(format("RMB", 2.675, 2, false).unwrap(), "¥2.68");
        assert_eq!(
            format("RMB", 0.01, 30, false).unwrap(),
            format!("¥0.01{}", "0".repeat(28))
        );
        assert_eq!(format("RMB", 9950.0, -2, false).unwrap(), "¥10,000");
        assert_eq!(format("RMB", 42.0, i64::MIN, false).unwrap(), "¥0");
        assert_eq!(
            format("RMB", 1e190, 0, false)
                .unwrap()
                .encode_utf16()
                .count(),
            255
        );
        assert_eq!(format("RMB", 1e191, 0, false), Err(ErrKind::Value));
        assert!(format("DOLLAR", 0.0, 127, false).is_ok());
        assert_eq!(format("DOLLAR", 0.0, 128, false), Err(ErrKind::Value));
    }

    #[test]
    fn value_recognizes_local_currency_and_euros() {
        use crate::formula::value::parse_formatted_number;
        let dollars = Locale::invariant("$");
        for text in ["¥100", "￥100", "100 $", "$100%", "$100€", "USD100"] {
            assert_eq!(
                parse_formatted_number(text, Some((&dollars, &dollars))),
                None,
                "{text}"
            );
        }
        for text in ["＄100", "€100", "100 €", "$ 100"] {
            assert_eq!(
                parse_formatted_number(text, Some((&dollars, &dollars))),
                Some(100.0),
                "{text}"
            );
        }
        for text in ["€(123)", "$ (123)", "(123) €"] {
            assert_eq!(
                parse_formatted_number(text, Some((&dollars, &dollars))),
                Some(-123.0),
                "{text}"
            );
        }
        for text in [
            "\u{a0}$123\u{a0}",
            "123\u{a0}€",
            "€(-123)",
            "€-(123)",
            "(123)$",
            "€(123)€",
        ] {
            assert_eq!(
                parse_formatted_number(text, Some((&dollars, &dollars))),
                None,
                "{text}"
            );
        }
        let yen = Locale::invariant("¥");
        assert_eq!(
            parse_formatted_number("￥100", Some((&yen, &yen))),
            Some(100.0)
        );
    }

    #[test]
    fn value_and_dollar_share_regional_separators_and_signs() {
        use crate::formula::value::parse_formatted_number;
        let mut euro = Locale::invariant("€");
        euro.positive = 3;
        euro.decimal = ",".into();
        euro.thousands = ".".into();
        let body = format!("{}{}56", euro.grouped("1234"), euro.decimal);
        for neg in 0..16 {
            euro.negative = neg;
            let text = euro.currency(&body, true);
            assert_eq!(
                parse_formatted_number(&text, Some((&euro, &euro))),
                Some(-1234.56),
                "{text}"
            );
        }
        assert_eq!(
            parse_formatted_number("1,234", Some((&euro, &euro))),
            Some(1.234)
        );
        assert_eq!(
            parse_formatted_number("1.234", Some((&euro, &euro))),
            Some(1234.0)
        );
        let mut rupee = Locale::invariant("₹");
        rupee.groups = vec![3, 2, 0];
        assert_eq!(
            parse_formatted_number("₹12,34,567", Some((&rupee, &rupee))),
            Some(1234567.0)
        );
        assert_eq!(
            parse_formatted_number("₹1,234,567", Some((&rupee, &rupee))),
            None
        );
    }

    #[test]
    fn locale_currency_and_grouping() {
        let mut locale = Locale::invariant("₹");
        locale.groups = vec![3, 2, 0];
        locale.positive = 3;
        locale.negative = 15;
        assert_eq!(locale.grouped("123456789"), "12,34,56,789");
        assert_eq!(locale.currency("12,34,56,789", false), "12,34,56,789 ₹");
        assert_eq!(locale.currency("1", true), "(1 ₹)");
        locale.groups = vec![3];
        assert_eq!(locale.grouped("123456789"), "123456,789");
    }
}
