//! 只保留有代表性的行号。预览和主区间都从规则实际引用的列计算。
use super::*;

pub(super) fn rule_sources(source: u32, rule: &Rule) -> Vec<u32> {
    let mut cols = Vec::new();
    match rule {
        Rule::Join(col) | Rule::Concat(_, col) => cols.extend([source, *col]),
        Rule::Template { inner, .. } => return rule_sources(source, inner),
        Rule::MultiConcat(parts) => {
            for part in parts {
                if let TemplatePart::Col(c) = part {
                    cols.push(*c);
                }
            }
        }
        Rule::Program(exprs) => {
            for expr in exprs {
                if let Expr::Substr { col, .. } | Expr::WholeCol { col, .. } = expr {
                    cols.push(*col);
                }
            }
        }
        _ => {}
    }
    if cols.is_empty() {
        cols.push(source);
    }
    cols.sort_unstable();
    cols.dedup();
    cols
}

// 只记录结构、不存储行内容。分隔符、数字段及金额边界用于避免短样本漏掉不同模板。
// 多列间“相同 / 不同”也作为特征，两个金额列的首个分歧即使出现在末行也能入选。
fn shape(text: &str) -> u64 {
    let mut prev = 0u64;
    let mut key = 0u64;
    let mut length = 0;
    for ch in text.chars().take(256) {
        length += 1;
        let class = if ch.is_ascii_digit() {
            1
        } else if ch.is_ascii_alphabetic() {
            2
        } else if ch.is_whitespace() {
            3
        } else if is_cjk(ch) && ch != '元' {
            4
        } else {
            ch as u64 + 5
        };
        if prev != class || class > 4 {
            key = key.wrapping_mul(131).wrapping_add(class);
        }
        prev = class;
    }
    key.rotate_left(9) ^ length
}

// A worker records row numbers and the first occurrence of each shape.
// The first 32 distinct shapes per block suffice for the global first 32.
#[derive(Default)]
pub(super) struct SampleBlock {
    shapes: HashSet<u64>,
    distinct: Vec<(u64, u32)>,
    pub(super) rows: Vec<u32>,
}

impl SampleBlock {
    pub(super) fn observe(&mut self, ctx: &DisplayCtx<'_>, row: u32, ordered: &[u32], first: &str) {
        self.rows.push(row);
        if self.distinct.len() < 32 {
            let mut key = shape(first);
            for &c in ordered.iter().skip(1).take(7) {
                let other = ctx.source(row, c).0;
                key = key.rotate_left(9) ^ shape(&other) ^ u64::from(first == other);
            }
            if self.shapes.insert(key) {
                self.distinct.push((key, row));
            }
        }
    }
}

#[derive(Default)]
pub(super) struct DiverseRows {
    shapes: HashSet<u64>,
    distinct: Vec<u32>,
    reservoir: Vec<u32>,
    seen: u64,
    last: Option<u32>,
    middle: Option<u32>,
}

impl DiverseRows {
    // Replay row numbers in worksheet order so the midpoint, reservoir and
    // candidate order are independent of CPU count and scheduling.
    pub(super) fn append(&mut self, block: SampleBlock, midpoint: u32) {
        for (key, row) in block.distinct {
            if self.distinct.len() == 32 {
                break;
            }
            if self.shapes.insert(key) {
                self.distinct.push(row);
            }
        }
        for row in block.rows {
            if self
                .middle
                .is_none_or(|r| r.abs_diff(midpoint) > row.abs_diff(midpoint))
            {
                self.middle = Some(row);
            }
            self.last = Some(row);
            self.seen += 1;
            if self.reservoir.len() < 48 {
                self.reservoir.push(row);
            } else {
                let slot = (self.seen.wrapping_mul(0x9e3779b97f4a7c15) >> 32) % self.seen;
                if slot < 48 {
                    self.reservoir[slot as usize] = row;
                }
            }
        }
    }

    pub(super) fn rows(self) -> Vec<u32> {
        // 保留首条、可见中点、末条和首次出现的模板，简单列表只需算 12 行候选。
        // 当长度、分隔符或列之间的对应关系变复杂时再提升上限。
        let limit = match self.distinct.len() {
            0..=2 => 12,
            3..=6 => 24,
            _ => 48,
        };
        let mut selected = self.distinct;
        for r in self
            .middle
            .into_iter()
            .chain(self.last)
            .chain(self.reservoir)
        {
            if selected.len() >= limit {
                break;
            }
            if !selected.contains(&r) {
                selected.push(r);
            }
        }
        selected.sort_unstable();
        selected
    }
}

fn preview_value(out: &str) -> String {
    if out.trim().is_empty() {
        return "未匹配".into();
    }
    let mut chars = out.chars();
    let mut value: String = chars
        .by_ref()
        .take(32)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.next().is_some() {
        value.push('…');
    }
    value
}

pub(super) fn amount(value: &str) -> Option<f64> {
    let s = value
        .trim()
        .trim_start_matches(['￥', '¥', '$', '€', '£'])
        .trim_end_matches(['%', '％', '元']);
    let n = if s.contains(',') {
        s.replace(',', "").parse().ok()?
    } else {
        s.parse::<f64>().ok()?
    };
    n.is_finite().then_some(n)
}

// 同一列的“只留数字”与有符号金额是一个常见的伪歧义，优先保留完整金额。
// 不同字段位置、不同列若均能解释示例且给出不同金额，则要求用户选择。
fn competing_amounts(left: &(u32, Rule), right: &(u32, Rule)) -> bool {
    if left.0 != right.0 {
        return true;
    }
    match (&left.1, &right.1) {
        (
            Rule::Field(Field::Number { index: a, .. }),
            Rule::Field(Field::Number { index: b, .. }),
        ) => a != b,
        _ => false,
    }
}

pub(super) fn candidate_previews(
    ctx: &DisplayCtx<'_>,
    ranked: &[(u32, Rule)],
    rows: &[u32],
) -> (Vec<Vec<String>>, bool) {
    let mut confirm = false;
    let mut samples = Vec::new();
    for &r in rows {
        let outputs: Vec<_> = ranked
            .iter()
            .map(|(col, rule)| rule.apply_ctx(&ctx.text(r, *col), ctx, r))
            .collect();
        let mut ambiguous = false;
        for (i, value) in outputs.iter().enumerate() {
            if value.is_empty() {
                continue;
            }
            let n = amount(value);
            for k in 0..i {
                if outputs[k].is_empty() || outputs[k] == *value {
                    continue;
                }
                // Names can also be ambiguous, e.g. applicant and payee were
                // identical in the example but differ in a later row.
                let different_labels = matches!((&ranked[i].1, &ranked[k].1),
                    (Rule::Context(a), Rule::Context(b))
                    if a.key().is_some() && b.key().is_some()
                        && (a.key() != b.key() || ranked[i].0 != ranked[k].0));
                if different_labels
                    || (competing_amounts(&ranked[i], &ranked[k])
                        && n.zip(amount(&outputs[k])).is_some_and(|(n, m)| n != m))
                {
                    ambiguous = true;
                }
            }
        }
        confirm |= ambiguous;
        let differs = outputs.iter().skip(1).any(|other| other != &outputs[0]);
        samples.push((!ambiguous, !differs, r, outputs));
    }
    samples.sort_by_key(|(ordinary, same, r, _)| (*ordinary, *same, *r));
    let mut previews = vec![Vec::new(); ranked.len()];
    for (_, _, r, outputs) in samples.into_iter().take(3) {
        for (preview, out) in previews.iter_mut().zip(outputs) {
            preview.push(format!("第 {} 行  {}", r + 1, preview_value(&out)));
        }
    }
    (previews, confirm)
}
