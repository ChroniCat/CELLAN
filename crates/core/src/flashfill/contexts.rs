//! Context is learned from the examples. A missing or ambiguous field produces
//! no output for that row, even when a positional slice would be possible.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextRule(Kind);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Label(String, Box<Rule>),
    Department,
    Actor,
    Mixed {
        formats: Vec<char>,
        first: bool,
        chinese: bool,
    },
}

impl ContextRule {
    pub(super) fn label(&self) -> String {
        match &self.0 {
            Kind::Label(key, inner) => match inner.as_ref() {
                Rule::Whole => format!("提取「{key}」字段"),
                _ => format!("「{key}」字段 · {}", inner.label()),
            },
            Kind::Department => "提取任职部门".into(),
            Kind::Actor => "提取办理人姓名".into(),
            Kind::Mixed { first, .. } => {
                format!("按示例格式提取{}段", if *first { "首" } else { "末" })
            }
        }
    }

    pub(super) fn key(&self) -> Option<&str> {
        if let Kind::Label(key, _) = &self.0 {
            Some(key)
        } else {
            None
        }
    }

    pub(super) fn masked(&self) -> bool {
        matches!(&self.0, Kind::Label(_, inner) if matches!(inner.as_ref(), Rule::Mask { .. }))
    }

    pub(super) fn apply(&self, src: &str, ctx: &DisplayCtx<'_>, row: u32) -> Option<String> {
        let value = match &self.0 {
            Kind::Label(key, inner) => {
                let value = unique_value(src, key)?;
                if matches!(inner.as_ref(), Rule::Field(Field::Number { .. }))
                    && ranked::number_span(value, 2).is_some()
                {
                    return None;
                }
                if matches!(inner.as_ref(), Rule::Mask { .. })
                    && !value.bytes().all(|c| c.is_ascii_digit())
                    && numeric_mask(value).as_ref() != Some(inner.as_ref())
                {
                    return None;
                }
                return Some(inner.apply_ctx(value, ctx, row));
            }
            Kind::Department => department(src)?,
            Kind::Actor => actor(src)?,
            Kind::Mixed {
                formats,
                first,
                chinese,
            } => {
                let (fmt, left, right) = pair(src)?;
                if !formats.contains(&fmt) || (*chinese && !chinese_pair(left, right)) {
                    return None;
                }
                if *first { left } else { right }
            }
        };
        Some(value.into())
    }
}

const ASSIGN: [char; 4] = [':', '：', '=', '＝'];

// Split only at field boundaries. Whitespace before a new assignment separates
// fields, but spaces in a value and commas in grouped numbers are significant.
fn labels(src: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = src;
    std::iter::from_fn(move || {
        while let Some((before, after)) = rest.split_once(ASSIGN) {
            let raw = before
                .trim_end()
                .rsplit(|c: char| separator(c) || c.is_whitespace())
                .next()?;
            let key = raw
                .strip_suffix("经办人")
                .filter(|prefix| prefix.ends_with('由'))
                .map_or(raw, |_| "经办人");
            let end = after
                .char_indices()
                .find_map(|(i, c)| {
                    if c == ','
                        && i > 0
                        && after.as_bytes()[i - 1].is_ascii_digit()
                        && after
                            .as_bytes()
                            .get(i + 1..i + 4)
                            .is_some_and(|s| s.iter().all(u8::is_ascii_digit))
                    {
                        return None;
                    }
                    if separator(c) {
                        return Some(i);
                    }
                    if ASSIGN.contains(&c) {
                        let prefix = after[..i].trim_end();
                        return prefix.rfind(char::is_whitespace).or(Some(i));
                    }
                    None
                })
                .unwrap_or(after.len());
            let value = after[..end].trim().trim_end_matches('。').trim_end();
            rest = &after[end..];
            if !key.is_empty()
                && key.chars().count() <= 24
                && key.starts_with(char::is_alphabetic)
                && key.chars().all(|c| c.is_alphanumeric() || c == '_')
                && !after.starts_with("//")
            {
                return Some((key, value));
            }
        }
        None
    })
}

fn separator(c: char) -> bool {
    matches!(
        c,
        ',' | '，' | ';' | '；' | '、' | '|' | '｜' | '\n' | '\r' | '\t' | '。'
    )
}

fn unique_value<'a>(src: &'a str, key: &str) -> Option<&'a str> {
    let mut values = labels(src).filter(|(k, _)| *k == key);
    let (_, value) = values.next()?;
    (!value.is_empty() && values.next().is_none()).then_some(value)
}

fn department(src: &str) -> Option<&str> {
    let s = src.trim().trim_end_matches('。');
    if s.matches('部').count() != 1 {
        return None;
    }
    let (before, after) = s.split_once('部')?;
    if !matches!(
        after,
        "" | "工作" | "任职" | "任职中" | "经理" | "主管" | "负责人" | "任经理" | "任主管"
    ) {
        return None;
    }
    for sep in ["任职于", "就职于", "现任", "来自", "调入", "在"] {
        if let Some((who, name)) = before.rsplit_once(sep) {
            if !short_name(who)
                || !(1..=12).contains(&name.chars().count())
                || !name.chars().all(is_cjk)
            {
                return None;
            }
            return Some(&s[who.len() + sep.len()..before.len() + '部'.len_utf8()]);
        }
    }
    None
}

fn short_name(s: &str) -> bool {
    (2..=4).contains(&s.chars().count())
        && s.chars().all(is_cjk)
        && !s.contains(['和', '与', '及', '由', '、'])
        && ![
            "今天", "上午", "下午", "明天", "昨天", "本次", "这张", "公司", "部门", "员工", "客户",
        ]
        .iter()
        .any(|word| s.contains(word))
}

fn actor(src: &str) -> Option<&str> {
    // Only accept a bounded slot before a known action. Never use the first
    // N characters of an unrelated sentence as a person's name.
    let s = src.trim().trim_end_matches('。');
    if s.matches('由').count() + s.matches("交给").count() > 1 {
        return None;
    }
    let actions = [
        "出面", "申请", "报销", "签约", "处理", "提交", "审批", "经办",
    ];
    let first_action = |phrase: &str| actions.iter().filter_map(|verb| phrase.find(verb)).min();
    let phrase = match s.split_once("交给").or_else(|| s.split_once('由')) {
        Some((before, after)) if first_action(before).is_none() => after,
        Some(_) => return None,
        None => s,
    };
    let prefix = &phrase[..first_action(phrase)?];
    let name = ["今天", "昨天", "明天", "上午", "下午", "今日"]
        .into_iter()
        .find_map(|time| prefix.strip_suffix(time))
        .unwrap_or(prefix);
    (short_name(name)
        && !name.ends_with(['费', '款', '单', '表', '部', '票', '目', '书', '务'])
        && !phrase.contains(separator))
    .then_some(name)
}

fn chinese_pair(left: &str, right: &str) -> bool {
    left.chars().chain(right.chars()).all(is_cjk)
}

fn pair(src: &str) -> Option<(char, &str, &str)> {
    let s = src.trim();
    let mut punctuation = s
        .char_indices()
        .filter(|(_, c)| !c.is_alphanumeric() && !c.is_whitespace());
    let (pos, left) = punctuation.next()?;
    let head = s[..pos].trim();
    let tail = &s[pos + left.len_utf8()..];
    let (fmt, value) = if let Some((_, right)) = BRACKET_PAIRS.iter().find(|(l, _)| *l == left) {
        let body = tail.strip_suffix(*right)?;
        punctuation.next()?;
        ('(', body.trim())
    } else {
        let fmt = ranked::delimiter(left);
        if !matches!(fmt, '-' | '/' | '|' | ',' | ';' | '_' | ':') {
            return None;
        }
        (fmt, tail.trim())
    };
    if punctuation.next().is_some() || head.is_empty() || value.is_empty() {
        return None;
    }
    Some((fmt, head, value))
}

// A masked example remains a masking instruction even if the source was
// already redacted. Never count punctuation as a hidden digit.
fn numeric_mask(want: &str) -> Option<Rule> {
    let digit = |c: char| c.is_ascii_digit();
    let mask = want.trim_matches(digit);
    let mask_char = mask.chars().next()?;
    if !matches!(mask_char, '*' | '#' | '•' | 'X' | 'x' | '·')
        || !mask.chars().all(|c| c == mask_char)
        || mask == want
    {
        return None;
    }
    Some(Rule::Mask {
        prefix: want.len() - want.trim_start_matches(digit).len(),
        suffix: want.len() - want.trim_end_matches(digit).len(),
        mask_char,
        mask_len: mask.chars().count(),
    })
}

pub(super) fn candidates(ex: &[(u32, String, String)], numeric: bool) -> Vec<Rule> {
    let mut out = vec![];
    let (_, src, want) = &ex[0];
    let mut push = |kind| out.push(Rule::Context(ContextRule(kind)));
    if department(src) == Some(want) {
        push(Kind::Department);
    }
    if actor(src) == Some(want) {
        push(Kind::Actor);
    }
    // Only generalize across formats explicitly demonstrated by the user.
    if ex.len() >= 2
        && let Some((_, head, _)) = pair(src)
    {
        let first = head == want;
        let mut formats = Vec::new();
        for (_, s, w) in ex {
            let Some((fmt, a, b)) = pair(s) else {
                formats.clear();
                break;
            };
            if (if first { a } else { b }) != w {
                formats.clear();
                break;
            }
            if !formats.contains(&fmt) {
                formats.push(fmt);
            }
        }
        if formats.len() >= 2 {
            let chinese = ex
                .iter()
                .all(|(_, s, _)| pair(s).is_some_and(|(_, a, b)| chinese_pair(a, b)));
            push(Kind::Mixed {
                formats,
                first,
                chinese,
            });
        }
    }
    for (key, value) in labels(src).take(32) {
        if value.is_empty() {
            continue;
        }
        let mut label = |inner| push(Kind::Label(key.into(), Box::new(inner)));
        if let Some(mask) = numeric_mask(want) {
            label(mask);
            continue;
        }
        if value == want && !numeric {
            label(Rule::Whole);
        }
        if want.contains(|c: char| c.is_ascii_digit()) && ranked::number_span(value, 2).is_none() {
            for canonical in [false, true] {
                let field = Field::Number {
                    index: 1,
                    canonical,
                    percent: want.ends_with('%'),
                };
                if field.extract(value).as_ref() == Some(want) {
                    label(Rule::Field(field));
                    // A later numeric example may require removing trailing zeros.
                    if ex.len() == 1 {
                        break;
                    }
                }
            }
        }
    }
    out
}
