//! 先要求所有示例精确匹配，再用待填行比较候选的覆盖、字段边界和输出差异。
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// 数值在文本中的相对位置。负索引从末尾计数。
    Number {
        index: isize,
        canonical: bool,
        percent: bool,
    },
    Mobile,
    FileStem,
    Bracketed,
    FirstCjk,
}

impl Field {
    pub(super) fn label(self) -> String {
        match self {
            Field::Number {
                index,
                percent,
                canonical,
            } => {
                let kind = if percent { "百分比" } else { "数值" };
                let detail = if canonical {
                    "，去除小数末尾零"
                } else {
                    ""
                };
                if index < 0 {
                    format!("提取倒数第 {} 个{kind}{detail}", index.unsigned_abs())
                } else {
                    format!("提取第 {index} 个{kind}{detail}")
                }
            }
            Field::Mobile => "提取 11 位手机号".into(),
            Field::FileStem => "提取不含扩展名的文件名".into(),
            Field::Bracketed => "提取括号内文字".into(),
            Field::FirstCjk => "提取第一段中文".into(),
        }
    }

    pub(super) fn extract(self, src: &str) -> Option<String> {
        match self {
            Field::Mobile => src
                .split(|c: char| !c.is_ascii_digit())
                .find(|s| s.len() == 11 && s.starts_with('1'))
                .map(str::to_owned),
            Field::FirstCjk => src
                .split(|c| !is_cjk(c))
                .find(|s| !s.is_empty())
                .map(str::to_owned),
            Field::FileStem => {
                let name = src.trim().rsplit(['/', '\\']).next()?;
                let (stem, ext) = name.rsplit_once('.')?;
                if stem.is_empty()
                    || stem.contains('@')
                    || !ext.starts_with(|c: char| c.is_ascii_alphabetic())
                    || !ext.chars().all(|c| c.is_ascii_alphanumeric())
                {
                    return None;
                }
                Some(stem.into())
            }
            Field::Bracketed => {
                let (pos, left) = src
                    .char_indices()
                    .find(|(_, c)| BRACKET_PAIRS.iter().any(|(l, _)| c == l))?;
                let (_, right) = BRACKET_PAIRS.iter().find(|(l, _)| *l == left)?;
                let (value, _) = src[pos + left.len_utf8()..].split_once(*right)?;
                Some(value.trim().into())
            }
            Field::Number {
                index,
                canonical,
                percent,
            } => {
                let (start, end) = number_span(src, index)?;
                if percent && !src[end..].trim_start().starts_with(['%', '％']) {
                    return None;
                }
                let field = &src[start..end];
                let mut value = if field.contains(',') {
                    field.replace(',', "")
                } else {
                    field.to_owned()
                };
                // 编号 A-123、日期 2025-03 的连字符不是负号。货币符号可位于负号任一侧。
                let mut before = src[..start].chars().rev().skip_while(|c| {
                    c.is_whitespace() || matches!(*c, '¥' | '￥' | '$' | '€' | '£')
                });
                if matches!(before.next(), Some('-' | '−' | '－'))
                    && !before.next().is_some_and(|c| c.is_ascii_alphanumeric())
                {
                    value.insert(0, '-');
                }
                if canonical && should_store_as_number(&value) {
                    value = TextTransform::CanonicalNumber.apply(&value);
                }
                if percent {
                    value.push('%');
                }
                Some(value)
            }
        }
    }
}

// FormattedNumber consists solely of ASCII characters. The byte boundaries
// are always UTF-8 boundaries, even when surrounded by full-width punctuation.
pub(super) fn number_span(src: &str, index: isize) -> Option<(usize, usize)> {
    let bytes = src.as_bytes();
    let mut pos = 0;
    let mut spans = std::iter::from_fn(|| {
        pos += bytes[pos..].iter().position(u8::is_ascii_digit)?;
        let start = pos;
        pos = formatted_number_end(bytes, pos);
        Some((start, pos))
    });
    match index {
        1.. => spans.nth(index as usize - 1),
        -1 => spans.last(),
        0 | isize::MIN => None,
        _ => pick_signed(&spans.collect::<Vec<_>>(), index),
    }
}

pub(super) fn fields(examples: &[(u32, String, String)]) -> Vec<Rule> {
    let mut fields = vec![
        Field::Mobile,
        Field::FileStem,
        Field::Bracketed,
        Field::FirstCjk,
    ];
    if let Some((_, src, want)) = examples.first() {
        let percent = want.ends_with('%');
        if want.chars().any(|ch| ch.is_ascii_digit()) {
            let chars: Vec<_> = src.chars().collect();
            let count = find_token_spans(&chars, TokenClass::FormattedNumber).len();
            for n in 1..=count.min(6) as isize {
                for index in [n, -n] {
                    for canonical in [false, true] {
                        fields.push(Field::Number {
                            index,
                            canonical,
                            percent,
                        });
                    }
                }
            }
        }
    }
    fields.into_iter().map(Rule::Field).collect()
}

// 只归一化定位用的标点，返回的字段仍保留源文本。
pub(super) fn delimiter(c: char) -> char {
    match c {
        '，' => ',',
        '：' => ':',
        '；' => ';',
        '－' | '—' | '–' => '-',
        '／' | '\\' => '/',
        '｜' => '|',
        c if c.is_whitespace() => ' ',
        c => c,
    }
}

pub(super) fn split(src: &str, c: char) -> impl DoubleEndedIterator<Item = &str> {
    let delim = delimiter(c);
    let matches = move |ch| delimiter(ch) == delim;
    let found = src.contains(matches);
    src.split(matches)
        .map(str::trim)
        .filter(move |s| found && (delim != ' ' || !s.is_empty()))
}

pub(super) fn split_once(src: &str, c: char) -> Option<&str> {
    let delim = delimiter(c);
    src.trim()
        .split_once(|ch| delimiter(ch) == delim)
        .map(|(_, s)| s.trim())
}

/// 优先具体语义，保留简单规则的原有顺序作为平局裁决。覆盖率是辅助信号，
/// 不能让误拼分机号、破坏负号等“总能输出”的规则压过结构正确的候选。
fn prior(rule: &Rule) -> i32 {
    match rule {
        Rule::Mask { .. } => 160,
        Rule::Context(rule) if rule.masked() => 170,
        Rule::Context(_) => 138,
        Rule::Whole => 115,
        Rule::Trim | Rule::Upper | Rule::Lower | Rule::TitleCase => 110,
        Rule::Join(_) | Rule::Concat(_, _) => 105,
        Rule::MultiConcat(_) => 102,
        Rule::Field(Field::Mobile | Field::FileStem | Field::Bracketed) => 108,
        Rule::Digits => 94,
        Rule::Field(Field::Number { .. }) => 92,
        Rule::BeforeFirst(_) | Rule::AfterFirst(_) | Rule::AfterLast(_) | Rule::Between(_, _) => 90,
        Rule::NthToken(_, _) => 88,
        Rule::Field(Field::FirstCjk) => 86,
        Rule::NonDigits => 83,
        Rule::Program(_) => 70,
        _ => 95,
    }
}

fn rank_on_sample(rule: &Rule, src: &str, out: &str) -> i32 {
    if out.trim().is_empty() {
        return -12;
    }
    // 金额字段也可能没有货币符号。不能因首行恰好是整数就丢掉后续的负号。
    let financial = || {
        src.contains(['%', '％', '元', '¥', '￥', '$', '€', '£'])
            || ["金额", "余额", "单价", "总价", "应收", "应付"]
                .iter()
                .any(|s| src.contains(s))
    };
    match rule {
        Rule::Digits => {
            let groups = src
                .split(|c: char| !c.is_ascii_digit())
                .filter(|s| !s.is_empty())
                .count();
            if groups > 1 || financial() || src.contains(['−', '－']) || src.starts_with('-') {
                return -22;
            }
        }
        Rule::AfterFirst(d) if out.contains(|c| delimiter(c) == delimiter(*d)) => return -8,
        Rule::Field(Field::Number { .. }) if financial() => {
            return 8;
        }
        _ => {}
    }
    0
}

pub(super) fn infer_ranked_candidates(
    ctx: &DisplayCtx<'_>,
    examples: &[(u32, String, String)],
    ordered_srcs: &[u32],
    neighbor_cols: &[u32],
    primary_src: u32,
    dst_col: u32,
    sample_rows: &[u32],
    amounts: &mut Vec<(u32, Rule)>,
) -> Vec<(u32, Rule)> {
    amounts.clear();
    if examples.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let numeric_examples = examples.iter().all(|(r, _, _)| {
        ctx.sheet
            .get(*r, dst_col)
            .is_some_and(|cell| matches!(cell.value, Value::Number(_)))
    });
    for &col in ordered_srcs {
        // The planner already captured the primary source for every example.
        // A missing secondary source disqualifies that column immediately.
        let other;
        let ex = if col == primary_src {
            if examples.iter().any(|(_, src, _)| src.trim().is_empty()) {
                continue;
            }
            examples
        } else {
            let Some(rows) = examples
                .iter()
                .map(|(r, _, dst)| {
                    let src = ctx.text(*r, col);
                    (!src.trim().is_empty()).then(|| (*r, src, dst.clone()))
                })
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            other = rows;
            &other
        };
        let aux = ordered_srcs
            .iter()
            .chain(neighbor_cols)
            .copied()
            .find(|&c| c != col);
        let start = candidates.len();
        for rule in contexts::candidates(ex, numeric_examples)
            .into_iter()
            .chain(build_semantic_phase0_candidates(ex, aux))
        {
            // 若数值型示例可直接匹配原精度，写入时会自动成为同一数值，无需重复选项。
            if numeric_examples
                && let Rule::Field(Field::Number {
                    canonical: true,
                    index,
                    percent,
                }) = rule
            {
                let raw = Field::Number {
                    index,
                    percent,
                    canonical: false,
                };
                if candidates[start..].contains(&(col, Rule::Field(raw))) {
                    continue;
                }
            }
            if ex
                .iter()
                .all(|(row, src, want)| rule.apply_ctx(src, ctx, *row) == *want)
            {
                candidates.push((col, rule));
            }
        }
    }
    // 脱敏列只提供安全候选，不能因短记录缺失而降级到原文或定长切片。
    let masked = |(_, rule): &(u32, Rule)| {
        matches!(rule, Rule::Mask { .. }) || matches!(rule, Rule::Context(c) if c.masked())
    };
    if candidates.iter().any(masked) {
        candidates.retain(masked);
    } else {
        if let Some(rule) = infer_multi_col_template(ctx, examples, neighbor_cols) {
            candidates.push((primary_src, rule));
        }
        // 高置信字段已有解时不展开昂贵的子串图，避免在长数字和重复字符上过度拟合。
        if candidates.is_empty() {
            if let Some(rule) = synthesize_program(ctx, examples, neighbor_cols, dst_col) {
                candidates.push((primary_src, rule));
            }
        }
    }

    // A matching sample is sufficient for ranking, but not proof that two
    // different price fields agree throughout the write range.
    amounts.extend(candidates.iter().filter(|(_, rule)| {
        matches!(rule, Rule::Field(Field::Number { .. }))
    }).cloned());
    let sample = sample_rows;
    // 即使选择了数千列，也只保留前五个不同结果的样本，避免拷贝整块选区。
    let mut scored: Vec<(i32, u32, Rule, Vec<String>)> = Vec::new();
    for (col, rule) in candidates {
        let mut points = 0;
        let mut outputs = Vec::with_capacity(sample.len());
        for &row in sample {
            let src = ctx.text(row, col);
            let out = rule.apply_ctx(&src, ctx, row);
            points += rank_on_sample(&rule, &src, &out);
            outputs.push(out);
        }
        let example = ctx.text(examples[0].0, col);
        let signal = rank_on_sample(&rule, &example, &examples[0].2);
        let constant = sample.len() >= 2 && outputs.iter().all(|out| *out == examples[0].2);
        let prior = prior(&rule) + signal - if constant { 26 } else { 0 };
        let score = prior * sample.len().max(1) as i32 + points;
        if let Some(idx) = scored.iter().position(|item| item.3 == outputs) {
            if scored[idx].0 >= score {
                continue;
            }
            scored.remove(idx);
        }
        let idx = scored.partition_point(|item| item.0 >= score);
        if idx < 5 {
            scored.insert(idx, (score, col, rule, outputs));
            scored.truncate(5);
        }
    }
    scored
        .into_iter()
        .map(|(_, col, rule, _)| (col, rule))
        .collect()
}
