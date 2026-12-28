//! 值类型与错误值（Excel 语义）

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrKind {
    Null,      // #NULL!
    Div0,      // #DIV/0!
    Value,     // #VALUE!
    Ref,       // #REF!
    Name,      // #NAME?
    Num,       // #NUM!
    Na,        // #N/A
    Circular,  // 循环引用
    Spill,     // #SPILL!（溢出区域被占用）
    Calc,      // #CALC!（动态数组/空数组/不支持的嵌套计算错误）
    Field,     // #FIELD!（字段/结构化属性错误）
}

impl ErrKind {
    pub fn text(&self) -> &'static str {
        match self {
            ErrKind::Null => "#NULL!",
            ErrKind::Div0 => "#DIV/0!",
            ErrKind::Value => "#VALUE!",
            ErrKind::Ref => "#REF!",
            ErrKind::Name => "#NAME?",
            ErrKind::Num => "#NUM!",
            ErrKind::Na => "#N/A",
            ErrKind::Circular => "#REF!",
            ErrKind::Spill => "#SPILL!",
            ErrKind::Calc => "#CALC!",
            ErrKind::Field => "#FIELD!",
        }
    }
}

impl ErrKind {
    /// 从 `#DIV/0!` 之类的文本还原错误种类（读文件、读修订日志都要用）。
    pub fn from_text(s: &str) -> Option<ErrKind> {
        Some(match s.trim().to_ascii_uppercase().as_str() {
            "#NULL!" => ErrKind::Null,
            "#DIV/0!" => ErrKind::Div0,
            "#VALUE!" => ErrKind::Value,
            "#REF!" => ErrKind::Ref,
            "#NAME?" => ErrKind::Name,
            "#NUM!" => ErrKind::Num,
            "#N/A" => ErrKind::Na,
            "#SPILL!" => ErrKind::Spill,
            "#CALC!" => ErrKind::Calc,
            "#FIELD!" => ErrKind::Field,
            _ => return None,
        })
    }
}

impl fmt::Display for ErrKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text())
    }
}

/// 二维数组（动态数组函数的返回值，Arc 共享支持多线程零拷贝传递）
#[derive(Clone, Debug, PartialEq)]
pub struct Array {
    pub rows: usize,
    pub cols: usize,
    pub data: std::sync::Arc<Vec<FValue>>,
}

impl Array {
    pub fn new(rows: usize, cols: usize, data: Vec<FValue>) -> Self {
        Self::from_shared(rows, cols, std::sync::Arc::new(data))
    }
    pub(super) fn from_shared(rows: usize, cols: usize, data: std::sync::Arc<Vec<FValue>>) -> Self {
        Self { rows, cols, data }
    }
    pub fn get(&self, r: usize, c: usize) -> FValue {
        self.data.get(r * self.cols + c).cloned().unwrap_or(FValue::Empty)
    }
    pub fn from_rows(rows: Vec<Vec<FValue>>) -> Self {
        let r = rows.len();
        let c = rows.first().map(|x| x.len()).unwrap_or(0);
        let mut data = Vec::with_capacity(r * c);
        for row in rows {
            for i in 0..c {
                data.push(row.get(i).cloned().unwrap_or(FValue::Empty));
            }
        }
        Self::new(r, c, data)
    }
}

/// 词法环境帧：<=4 个局部变量（99% 的 LAMBDA/LET 调用）直接在栈上内联，零堆分配与零空槽原子计数
#[derive(Clone, Debug, PartialEq)]
pub enum EnvFrame {
    Small {
        len: u8,
        slots: [(Option<std::sync::Arc<str>>, FValue); 4],
    },
    Map(std::collections::HashMap<String, FValue>),
}

impl Default for EnvFrame {
    fn default() -> Self {
        Self::new_small()
    }
}

impl EnvFrame {
    #[inline]
    pub const fn new_small() -> Self {
        Self::Small {
            len: 0,
            slots: [
                (None, FValue::Empty),
                (None, FValue::Empty),
                (None, FValue::Empty),
                (None, FValue::Empty),
            ],
        }
    }

    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        if cap <= 4 {
            Self::new_small()
        } else {
            Self::Map(std::collections::HashMap::with_capacity(cap))
        }
    }

    /// Pre-initialize parameter names once so repeated `BYROW`/`MAP` invocations overwrite
    /// values in-place with zero `Arc<str>` clones, zero string comparisons, and zero allocations.
    #[inline]
    pub fn init_params(params: &[std::sync::Arc<str>]) -> Self {
        if params.len() <= 4 {
            let mut frame = Self::new_small();
            if let Self::Small { len, slots } = &mut frame {
                for (i, p) in params.iter().enumerate() {
                    slots[i].0 = Some(p.clone());
                }
                *len = params.len() as u8;
            }
            frame
        } else {
            let mut m = std::collections::HashMap::with_capacity(params.len());
            for p in params {
                m.insert(p.to_string(), FValue::Empty);
            }
            Self::Map(m)
        }
    }

    /// Overwrite parameter values in-place on a uniquely owned frame (`Arc::get_mut`).
    #[inline]
    pub fn set_params_in_place(&mut self, params: &[std::sync::Arc<str>], vals: &mut [FValue]) {
        match self {
            Self::Small { len, slots } if params.len() <= 4 && (*len as usize) == params.len() => {
                for (i, v) in vals.iter_mut().enumerate().take(params.len()) {
                    slots[i].1 = std::mem::replace(v, FValue::Empty);
                }
            }
            Self::Small { len, slots } if params.len() <= 4 => {
                for i in 0..*len as usize {
                    slots[i] = (None, FValue::Empty);
                }
                for (i, p) in params.iter().enumerate() {
                    let v = vals
                        .get_mut(i)
                        .map_or(FValue::Empty, |x| std::mem::replace(x, FValue::Empty));
                    slots[i] = (Some(p.clone()), v);
                }
                *len = params.len() as u8;
            }
            Self::Map(m) => {
                for (i, p) in params.iter().enumerate() {
                    let v = vals
                        .get_mut(i)
                        .map_or(FValue::Empty, |x| std::mem::replace(x, FValue::Empty));
                    if let Some(slot) = m.get_mut(p.as_ref()) {
                        *slot = v;
                    } else {
                        m.insert(p.to_string(), v);
                    }
                }
            }
            _ => {
                let mut m = std::collections::HashMap::with_capacity(params.len());
                for (i, p) in params.iter().enumerate() {
                    let v = vals
                        .get_mut(i)
                        .map_or(FValue::Empty, |x| std::mem::replace(x, FValue::Empty));
                    m.insert(p.to_string(), v);
                }
                *self = Self::Map(m);
            }
        }
    }

    /// Drop stored parameter values while retaining pre-bound parameter names so `Arc<Array>`
    /// arguments (e.g. `BYROW`/`BYCOL` row buffers) return to `strong_count == 1` immediately.
    #[inline]
    pub fn clear_values_keep_keys(&mut self) {
        match self {
            Self::Small { len, slots } => {
                for i in 0..*len as usize {
                    slots[i].1 = FValue::Empty;
                }
            }
            Self::Map(m) => {
                for v in m.values_mut() {
                    *v = FValue::Empty;
                }
            }
        }
    }

    /// Clear all bindings so a uniquely owned frame can be recycled across `LET` evaluations.
    #[inline]
    pub fn clear(&mut self) {
        match self {
            Self::Small { len, slots } => {
                for i in 0..*len as usize {
                    slots[i] = (None, FValue::Empty);
                }
                *len = 0;
            }
            Self::Map(m) => {
                m.clear();
            }
        }
    }

    #[inline]
    pub fn has_lambda(&self) -> bool {
        match self {
            Self::Small { len, slots } => slots[..*len as usize]
                .iter()
                .any(|(_, v)| matches!(v, FValue::Lambda(_))),
            Self::Map(m) => m.values().any(|v| matches!(v, FValue::Lambda(_))),
        }
    }

    #[inline]
    pub fn for_each_key(&self, mut f: impl FnMut(&str)) {
        match self {
            Self::Small { len, slots } => {
                for (k, _) in &slots[..*len as usize] {
                    if let Some(name) = k.as_deref() {
                        f(name);
                    }
                }
            }
            Self::Map(m) => {
                for k in m.keys() {
                    f(k.as_str());
                }
            }
        }
    }

    #[inline]
    pub fn get(&self, name: &str) -> Option<&FValue> {
        match self {
            Self::Small { len, slots } => {
                for i in (0..*len as usize).rev() {
                    if let Some(k) = slots[i].0.as_deref()
                        && (k == name || k.eq_ignore_ascii_case(name))
                    {
                        return Some(&slots[i].1);
                    }
                }
                None
            }
            Self::Map(m) => m.get(name).or_else(|| {
                m.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v)
            }),
        }
    }

    #[inline]
    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    #[inline]
    pub fn insert_arc(&mut self, name: std::sync::Arc<str>, val: FValue) {
        self.insert(name, val);
    }

    #[inline]
    pub fn insert(&mut self, name: impl Into<std::sync::Arc<str>>, val: FValue) {
        let name = name.into();
        match self {
            Self::Small { len, slots } => {
                for i in 0..*len as usize {
                    if let Some(k) = slots[i].0.as_deref()
                        && (k == name.as_ref() || k.eq_ignore_ascii_case(name.as_ref()))
                    {
                        slots[i].1 = val;
                        return;
                    }
                }
                if (*len as usize) < 4 {
                    slots[*len as usize] = (Some(name), val);
                    *len += 1;
                } else {
                    let mut map = std::collections::HashMap::with_capacity(8);
                    for slot in slots.iter_mut() {
                        let (k, v) = std::mem::replace(slot, (None, FValue::Empty));
                        if let Some(key) = k {
                            map.insert(key.to_string(), v);
                        }
                    }
                    map.insert(name.to_string(), val);
                    *self = Self::Map(map);
                }
            }
            Self::Map(m) => {
                m.insert(name.to_string(), val);
            }
        }
    }
}

/// 一等公民的 LAMBDA：LET(f, LAMBDA(x, x+1), f(1)) 需要把函数当值传
#[derive(Clone, Debug, PartialEq)]
pub struct LambdaVal {
    pub params: Vec<std::sync::Arc<str>>,
    /// Only a contiguous suffix of the declared parameters can be optional.
    pub(super) required: usize,
    pub(super) env_extra: Vec<Option<std::sync::Arc<super::EnvExtra>>>,
    pub(super) name_scope: super::NameScope,
    pub body: crate::formula::Node,
    /// 定义时捕获的环境（词法闭包：内层 LAMBDA 要能看见外层的参数）
    pub env: Vec<std::sync::Arc<EnvFrame>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FValue {
    Empty,
    Number(f64),
    Text(crate::model::CellText),
    Bool(bool),
    Error(ErrKind),
    Array(std::sync::Arc<Array>),
    Lambda(std::sync::Arc<LambdaVal>),
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FValue>();
};

impl FValue {
    #[inline]
    pub fn text(s: impl Into<crate::model::CellText>) -> Self {
        FValue::Text(s.into())
    }

    pub fn number(n: f64) -> Self {
        if n.is_nan() || n.is_infinite() {
            FValue::Error(ErrKind::Num)
        } else {
            FValue::Number(n)
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, FValue::Error(_))
    }

    /// 数组 → 左上角元素（隐式交集）
    pub fn scalar(&self) -> FValue {
        match self {
            FValue::Array(a) => a.get(0, 0),
            other => other.clone(),
        }
    }

    pub fn as_array(&self) -> Option<std::sync::Arc<Array>> {
        match self {
            FValue::Array(a) => Some(a.clone()),
            _ => None,
        }
    }

    pub fn err(e: ErrKind) -> Self {
        FValue::Error(e)
    }

    /// 显示文本（与界面一致）
    pub fn display(&self) -> String {
        match self {
            FValue::Array(a) => a.get(0, 0).display(),
            FValue::Empty => String::new(),
            FValue::Number(n) => crate::model::format_number(*n),
            FValue::Text(s) => s.to_string(),
            FValue::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
            FValue::Error(e) => e.text().to_string(),
            FValue::Lambda(_) => "#FUNC!".into(),
        }
    }

    /// 标量 → 数字（Excel 的强制转换：文本可转就转，布尔 TRUE=1）
    pub fn to_number(&self) -> Result<f64, ErrKind> {
        match self {
            FValue::Array(a) => a.get(0, 0).to_number(),
            FValue::Empty => Ok(0.0),
            FValue::Number(n) => Ok(*n),
            FValue::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            FValue::Text(s) => parse_excel_criteria_number(s).ok_or(ErrKind::Value),
            FValue::Error(e) => Err(*e),
            FValue::Lambda(_) => Err(ErrKind::Value),
        }
    }

    pub(crate) fn cell_text(&self) -> Result<crate::model::CellText, ErrKind> {
        match self {
            FValue::Array(a) => a.get(0, 0).cell_text(),
            FValue::Text(text) => Ok(text.clone()),
            FValue::Empty => Ok(crate::model::CellText::default()),
            FValue::Number(n) => Ok(crate::model::with_formatted_number(
                *n,
                crate::model::CellText::from_interned,
            )),
            FValue::Bool(b) => Ok(crate::model::CellText::from_interned(if *b {
                "TRUE"
            } else {
                "FALSE"
            })),
            FValue::Lambda(_) => Ok(crate::model::CellText::from_interned("#FUNC!")),
            FValue::Error(e) => Err(*e),
        }
    }

    /// 标量 → 文本
    pub fn to_text(&self) -> Result<String, ErrKind> {
        match self {
            FValue::Array(a) => a.get(0, 0).to_text(),
            FValue::Error(e) => Err(*e),
            other => Ok(other.display()),
        }
    }

    /// 逻辑判断（数字 0=false，非 0=true；文本精确 TRUE/FALSE，不 trim 空格）
    pub fn to_bool(&self) -> Result<bool, ErrKind> {
        match self {
            FValue::Array(a) => a.get(0, 0).to_bool(),
            FValue::Empty => Ok(false),
            FValue::Bool(b) => Ok(*b),
            FValue::Number(n) => Ok(*n != 0.0),
            FValue::Text(s) => {
                if s.eq_ignore_ascii_case("TRUE") {
                    Ok(true)
                } else if s.eq_ignore_ascii_case("FALSE") {
                    Ok(false)
                } else {
                    Err(ErrKind::Value)
                }
            }
            FValue::Error(e) => Err(*e),
            FValue::Lambda(_) => Err(ErrKind::Value),
        }
    }

    /// 比较：返回 -1/0/1；类型不同按 Excel 规则（数字 < 文本 < 布尔）
    pub fn compare(&self, other: &FValue) -> Result<std::cmp::Ordering, ErrKind> {
        use std::cmp::Ordering;
        // Excel 的跨类型排序：数字 < 文本 < 布尔。空引用不参与排序，
        // 先按对方的类型强制成 0 / "" / FALSE（=A1=0、=A1=""、=A1=FALSE 都为 TRUE）。
        fn rank(v: &FValue) -> u8 {
            match v {
                FValue::Empty => 0,
                FValue::Number(_) => 1,
                FValue::Text(_) => 2,
                FValue::Bool(_) => 3,
                FValue::Error(_) => 4,
                FValue::Array(_) => 5,
                FValue::Lambda(_) => 6,
            }
        }
        Ok(match (self, other) {
            (FValue::Error(e), _) | (_, FValue::Error(e)) => return Err(*e),
            (FValue::Number(x), FValue::Number(y)) => {
                // 仅吸收非精确整数间的 IEEE-754 1–2 ULP 舍入噪声（如 0.1+0.2 vs 0.3，相对误差 ~1.85e-16），
                // 精确整数（fract()==0）不做近似归零，且容差 2*f64::EPSILON (~4.44e-16) 严格小于
                // 15 位有效数字最小间隔 (1e-15)，避免大额对账差额被误判相等。
                let scale = x.abs().max(y.abs());
                let both_exact_int = x.fract() == 0.0 && y.fract() == 0.0;
                if !both_exact_int && scale > 0.0 && (x - y).abs() <= scale * (2.0 * f64::EPSILON) {
                    Ordering::Equal
                } else {
                    x.partial_cmp(y).unwrap_or(Ordering::Equal)
                }
            }
            (FValue::Text(x), FValue::Text(y)) if x.unpaired_units().is_some() || y.unpaired_units().is_some() => x.utf16().cmp(&y.utf16()),
            (FValue::Text(x), FValue::Text(y)) => compare_text(x, y),
            (FValue::Bool(x), FValue::Bool(y)) => x.cmp(y),
            (FValue::Empty, FValue::Number(n)) => 0.0_f64.partial_cmp(n).unwrap_or(Ordering::Equal),
            (FValue::Empty, FValue::Text(s)) => "".cmp(s.as_ref()),
            (FValue::Empty, FValue::Bool(b)) => false.cmp(b),
            (_, FValue::Empty) if !matches!(self, FValue::Empty) => return other.compare(self).map(Ordering::reverse),
            (FValue::Empty, _) => Ordering::Equal,
            _ => rank(self).cmp(&rank(other)),
        })
    }
}

/// Worksheet comparison follows the same Chinese collation as the grid's default sort.
pub(super) fn compare_text(a: &str, b: &str) -> std::cmp::Ordering {
    if a.eq_ignore_ascii_case(b) {
        return std::cmp::Ordering::Equal;
    }
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if a.is_ascii() && b.is_ascii() {
        // Common-prefix zero-allocation fast path: handles codes with `-`, `_`, `/`, `.`
        // (e.g. `"ORD-0001"` vs `"ORD-0002"`) as well as pure alphanumeric strings.
        // Because identical printable-ASCII prefixes produce identical primary weights,
        // the first differing ASCII-alphanumeric byte (or pure-alnum length difference)
        // decides the order strictly before any secondary/quaternary punctuation weights.
        let min_len = ab.len().min(bb.len());
        let mut i = 0usize;
        while i < min_len {
            let ca = ab[i];
            let cb = bb[i];
            if !(0x20..=0x7E).contains(&ca) || !(0x20..=0x7E).contains(&cb) {
                break;
            }
            let la = ca.to_ascii_lowercase();
            let lb = cb.to_ascii_lowercase();
            if la != lb {
                if ca.is_ascii_alphanumeric() && cb.is_ascii_alphanumeric() {
                    return la.cmp(&lb);
                }
                break;
            }
            i += 1;
        }
        if i == min_len
            && ab[i..].iter().all(|c| c.is_ascii_alphanumeric())
            && bb[i..].iter().all(|c| c.is_ascii_alphanumeric())
        {
            return ab.len().cmp(&bb.len());
        }
    }
    crate::collate::formula_text_key(a, false).cmp(&crate::collate::formula_text_key(b, false))
}

/// Discard excess mantissa digits before converting to binary so they cannot
/// round the fifteenth significant digit of long identifiers and amounts.
pub(super) fn parse_excel_decimal(s: &str) -> Option<f64> {
    let mut normalized;
    let mut input = s;
    if s.len() > 15 {
        let mantissa = s.split(['e', 'E']).next()?;
        let mut digits = mantissa.bytes().enumerate()
            .filter(|(_, b)| b.is_ascii_digit())
            .skip_while(|(_, b)| *b == b'0');
        if let Some((first_extra, _)) = digits.nth(15) {
            normalized = s.as_bytes().to_vec();
            for b in &mut normalized[first_extra..mantissa.len()] {
                if b.is_ascii_digit() {
                    *b = b'0';
                }
            }
            input = std::str::from_utf8(&normalized).ok()?;
        }
    }
    input.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn unsigned_mixed_fraction(s: &str) -> Option<f64> {
    let (whole, fraction) = s.split_once(' ')?;
    let (num, den) = fraction.split_once('/')?;
    let unsigned = |part: &str| {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parse_excel_decimal(part)
    };
    // Excel accepts up to five numerator/denominator digits, each at most 32767.
    if num.len() > 5 || den.len() > 5 {
        return None;
    }
    let numerator = unsigned(num)?;
    let denominator = unsigned(den)?;
    if numerator > i16::MAX as f64 || denominator == 0.0 || denominator > i16::MAX as f64 {
        return None;
    }
    Some(unsigned(whole)? + numerator / denominator)
}

/// Formatted-number parser shared by `FValue::to_number()` (`--`/arithmetic)
/// and conditional criteria (`Crit::parse` / `CondCrit::parse_str`).
///
/// Accepts:
/// - Optional leading/trailing whitespace
/// - Optional outer accounting parentheses `(...)` for negative (no inner `+`/`-`)
/// - Optional leading `+`/`-` and optional single properly-placed currency symbol
///   (`$`, `¥` U+00A5, `￥` U+FFE5) before or right after sign/paren
/// - Strict 3-digit comma grouping in the integer part (`1,234.56` OK; rejects
///   `"1,23,456"`, `"12,34"`, `",123"`, `"1.23,45"`, `"1000,000"`)
/// - Optional trailing `%` (mutually exclusive with currency; divides by 100)
/// - Scientific notation (`1.5E3`, without commas)
/// - Finite `f64` results only (rejects `"INF"`, `"NaN"`, `"1e309"`)
pub(crate) fn parse_excel_formatted_number(s: &str) -> Option<f64> {
    parse_formatted_number(s, None)
}

pub(super) fn parse_value_number(s: &str) -> Option<f64> {
    parse_formatted_number(s, Some((&super::number_text::CURRENCY, &super::number_text::NUMBER)))
}

pub(super) fn parse_formatted_number(
    s: &str,
    formats: Option<(&super::number_text::Locale, &super::number_text::Locale)>,
) -> Option<f64> {
    let locale = formats.map(|(currency, _)| currency);
    let folded;
    fn trim(s: &str, regional: bool) -> &str {
        if regional { s.trim_matches(' ') } else { s.trim() }
    }
    let raw = trim(s, locale.is_some());
    let raw = if !raw.is_ascii() && raw.chars().any(|c| ('！'..='～').contains(&c)) {
        folded = raw.chars().map(|c| match c {
            '！'..='～' => char::from_u32(c as u32 - 0xfee0).unwrap(),
            _ => c,
        }).collect::<String>();
        folded.as_str()
    } else {
        raw
    };
    if raw.is_empty() {
        return None;
    }
    // Fast zero-allocation path for plain ASCII numbers (no commas, parens, currency, or %).
    if formats.is_none_or(|(_, number)| number.ascii_decimal()) && raw
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-' | b'e' | b'E'))
    {
        return parse_excel_decimal(raw)
            .map(|n| if n == 0.0 { 0.0 } else { n });
    }

    fn strip_currency<'a>(s: &'a str, locale: Option<&super::number_text::Locale>) -> Option<&'a str> {
        let Some(locale) = locale else {
            return s.strip_prefix('$').or_else(|| s.strip_prefix('¥')).or_else(|| s.strip_prefix('￥'));
        };
        if matches!(locale.symbol.as_str(), "¥" | "￥") {
            if let Some(after) = s.strip_prefix(['¥', '￥']) { return Some(after); }
        }
        s.strip_prefix('€').or_else(|| {
            if locale.symbol.is_empty() { None } else { s.strip_prefix(&locale.symbol) }
        })
    }

    // A region can put its minus sign between the number and the suffix, or after both.
    let explicit_negative = locale.and_then(|fmt| fmt.negative_currency_body(raw));
    let (mut neg_parens, mut rest) = if let Some(body) = explicit_negative {
        (true, body.trim_matches(' '))
    } else if raw.starts_with('(') && raw.ends_with(')') && raw.len() >= 2 {
        (true, trim(&raw[1..raw.len() - 1], locale.is_some()))
    } else {
        (false, raw)
    };
    if rest.is_empty() {
        return None;
    }

    let mut neg = false;
    let mut has_sign = false;
    let mut has_currency = explicit_negative.is_some();

    if !neg_parens {
        if let Some(after) = rest.strip_prefix('-') {
            neg = true;
            has_sign = true;
            rest = if locale.is_some() { after.trim_start_matches(' ') } else { after };
        } else if let Some(after) = rest.strip_prefix('+') {
            has_sign = true;
            rest = if locale.is_some() { after.trim_start_matches(' ') } else { after };
        }
    }

    let maybe_curr = if has_sign && locale.is_none() { rest.trim_start() } else { rest };
    if !has_currency && let Some(after_curr) = strip_currency(maybe_curr, locale) {
        has_currency = true;
        rest = if locale.is_some() { after_curr.trim_start_matches(' ') } else { after_curr.trim_start() };
    }

    if !neg_parens && !has_sign && has_currency {
        if let Some(after) = rest.strip_prefix('-') {
            neg = true;
            has_sign = true;
            rest = if locale.is_some() { after.trim_start_matches(' ') } else { after };
        } else if let Some(after) = rest.strip_prefix('+') {
            has_sign = true;
            rest = if locale.is_some() { after.trim_start_matches(' ') } else { after };
        }
    }

    if let Some(locale) = locale {
        let suffix = rest.strip_suffix('€').or_else(|| {
            if locale.suffix_symbol() && !locale.symbol.is_empty() {
                rest.strip_suffix(&locale.symbol)
            } else { None }
        });
        if let Some(before) = suffix {
            if has_currency { return None; }
            has_currency = true;
            rest = before.trim_end_matches(' ');
        }
    }

    // Currency can also be outside the accounting parentheses: €(123) or (123) €.
    if locale.is_some() && has_currency && !neg_parens && !has_sign
        && let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        neg_parens = true;
        rest = inner.trim_matches(' ');
    }
    if rest.is_empty()
        || rest.starts_with(char::is_whitespace)
        || rest.starts_with('+')
        || rest.starts_with('-')
        || strip_currency(rest, locale).is_some()
    {
        return None;
    }

    let is_percent = if let Some(before_pct) = rest.strip_suffix('%') {
        if has_currency {
            return None;
        }
        rest = if locale.is_some() { before_pct.trim_end_matches(' ') } else { before_pct.trim_end() };
        true
    } else {
        false
    };
    let normalized;
    if let Some((currency, number)) = formats {
        let format = if has_currency { currency } else { number };
        normalized = format.normalize(rest)?;
        rest = &normalized;
    }
    if rest.is_empty() || !rest.is_ascii() {
        return None;
    }

    if rest.contains('/') {
        let fraction = unsigned_mixed_fraction(rest)?;
        let val = if is_percent { fraction / 100.0 } else { fraction };
        return val.is_finite().then_some(if neg || neg_parens { -val } else { val });
    }

    // Optional scientific notation exponent (e.g. 1.5E3, 1e-4)
    let (mantissa, exp_part) = if let Some(idx) = rest.find(['e', 'E']) {
        let m = &rest[..idx];
        let e = &rest[idx + 1..];
        let e_digits = e
            .strip_prefix('+')
            .or_else(|| e.strip_prefix('-'))
            .unwrap_or(e);
        if e_digits.is_empty() || !e_digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (m, Some(e))
    } else {
        (rest, None)
    };

    // Split mantissa into integer + optional fractional part
    let (int_part, frac_part) = if let Some(dot) = mantissa.find('.') {
        let i = &mantissa[..dot];
        let f = &mantissa[dot + 1..];
        if !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (i, Some(f))
    } else {
        (mantissa, None)
    };

    let has_comma = int_part.contains(',');
    let int_has_digits = if has_comma {
        if exp_part.is_some() {
            return None;
        }
        let mut groups = int_part.split(',');
        let first = groups.next()?;
        if !(1..=3).contains(&first.len()) || !first.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        for grp in groups {
            if grp.len() != 3 || !grp.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        true
    } else {
        if !int_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        !int_part.is_empty()
    };

    let frac_has_digits = frac_part.is_some_and(|f| !f.is_empty());
    if !int_has_digits && !frac_has_digits {
        return None;
    }

    let mut n: f64 = if has_comma {
        let mut cleaned = String::with_capacity(rest.len());
        for b in int_part.bytes() {
            if b != b',' {
                cleaned.push(b as char);
            }
        }
        if let Some(f) = frac_part {
            cleaned.push('.');
            cleaned.push_str(f);
        }
        if let Some(e) = exp_part {
            cleaned.push('e');
            cleaned.push_str(e);
        }
        parse_excel_decimal(&cleaned)?
    } else {
        parse_excel_decimal(rest)?
    };

    if !n.is_finite() {
        return None;
    }
    if is_percent {
        n /= 100.0;
        if !n.is_finite() {
            return None;
        }
    }
    if neg || neg_parens {
        n = -n;
    }
    Some(if n == 0.0 { 0.0 } else { n })
}

/// Parse either a strict Excel formatted number or an Excel date/time string
/// using the currently active workbook date system (`1900` / `1904`).
#[inline]
pub(crate) fn parse_excel_criteria_number(s: &str) -> Option<f64> {
    if let Some(n) = parse_excel_formatted_number(s) {
        return Some(n);
    }
    let t = s.trim();
    if !t.is_empty()
        && t.bytes()
            .any(|b| matches!(b, b'-' | b'/' | b':' | b' ' | b'\t') || b >= 0x80)
        && let Some(serial) = super::extra::parse_excel_datetime_str(
            t,
            super::functions::current_date_system().is_1904(),
        )
    {
        return Some(if serial == 0.0 { 0.0 } else { serial });
    }
    None
}

/// Date-system-independent superset check for whether a non-coerced text cell could
/// ever be parsed by [`parse_excel_criteria_number`] (formatted numbers like `"1,000"`,
/// `"12.5%"`, currency, or date/time strings like `"2024-01-15"`). Plain text headers
/// (e.g. `"年份"`, `"Amount"`, `"SKU-001"`) return `false` in nanoseconds so whole-column
/// numeric `SUMIF(S)`/`COUNTIF(S)` keep hitting shared indexes and `GroupedCriteria`.
#[inline]
pub(crate) fn text_could_be_formatted_criteria_number(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let has_digit = if t.is_ascii() {
        t.bytes().any(|b| b.is_ascii_digit())
    } else {
        t.chars()
            .any(|c| c.is_ascii_digit() || ('０'..='９').contains(&c))
    };
    if !has_digit {
        return false;
    }
    if parse_excel_formatted_number(t).is_some() {
        return true;
    }
    // 1900 date system accepts a strict superset of calendar dates compared to 1904.
    t.bytes()
        .any(|b| matches!(b, b'-' | b'/' | b':' | b' ' | b'\t') || b >= 0x80)
        && super::extra::parse_excel_datetime_str(t, false).is_some()
}

/// 字符数→显示宽度无关的截断（供 UI 用）
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_text_fast_path_matches_collation_on_codes_and_punctuation() {
        let samples = [
            "",
            "0",
            "9",
            "a",
            "A",
            "a1",
            "a10",
            "a2",
            "a-",
            "a--",
            "a-1",
            "a-2",
            "A-1",
            "a-b",
            "aa",
            "ab",
            "ORD-0001",
            "ORD-0002",
            "ord-0001",
            "ORD-00010",
            "ORD-0010",
            "INV_2025/001",
            "INV_2025/002",
            "SKU.100",
            "SKU.200",
            "foo'bar",
            "foobar",
        ];
        for &a in &samples {
            for &b in &samples {
                let got = compare_text(a, b);
                let expected = crate::collate::formula_text_key(a, false)
                    .cmp(&crate::collate::formula_text_key(b, false));
                assert_eq!(got, expected, "mismatch comparing {a:?} vs {b:?}");
            }
        }
    }
}
