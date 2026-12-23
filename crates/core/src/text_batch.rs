//! 「批量处理文本」的规则：给选区里的文字加头加尾、按位置截取、按字符类型筛、清理空白。
//!
//! 这里只读工作表，算出要写的格子和跳过的原因。写入由调用方通过统一事务提交。

use crate::model::{Cell, DateSystem, Sheet, Value};
use crate::style::StyleTable;
use crate::tx::CellWrite;
use anyhow::{Result, ensure};
use std::collections::HashSet;

/// 单元格能存的最大长度（UTF-16 码元）。
const MAX_UTF16: usize = 32_767;
/// 预览里最多列这么多格。
pub const SAMPLES: usize = 6;
/// 预览里的文字只取开头这么多字符。
const SAMPLE_CHARS: usize = 120;
const CANCEL_EVERY: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// 开头几个字符
    First(u32),
    /// 末尾几个字符
    Last(u32),
    /// 从第 `from` 个字符（从 1 数）起的 `count` 个
    Middle { from: u32, count: u32 },
}

/// 字符类型。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds {
    pub digits: bool,
    pub letters: bool,
    pub han: bool,
    /// 标点和其他符号
    pub symbols: bool,
    pub spaces: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Breaks {
    #[default]
    Keep,
    Remove,
    Space,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Spaces {
    Keep,
    /// 去掉首尾空格，中间连续的只留一个
    #[default]
    Extra,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextOp {
    Add { prefix: String, suffix: String },
    Cut { part: Part, keep: bool },
    Filter { kinds: Kinds, keep: bool },
    Clean { breaks: Breaks, spaces: Spaces },
}

impl TextOp {
    /// 参数还没填好，做了也不会有变化。
    pub fn is_blank(&self) -> bool {
        match self {
            Self::Add { prefix, suffix } => prefix.is_empty() && suffix.is_empty(),
            Self::Cut { part, .. } => {
                matches!(part, Part::First(0) | Part::Last(0) | Part::Middle { count: 0, .. })
            }
            Self::Filter { kinds, .. } => *kinds == Kinds::default(),
            Self::Clean { breaks, spaces } => *breaks == Breaks::Keep && *spaces == Spaces::Keep,
        }
    }

    pub fn apply(&self, text: &str) -> String {
        match self {
            Self::Add { prefix, suffix } => format!("{prefix}{text}{suffix}"),
            Self::Cut { part, keep } => cut(text, *part, *keep),
            Self::Filter { kinds, keep } => filter(text, *kinds, *keep),
            Self::Clean { breaks, spaces } => clean(text, *breaks, *spaces),
        }
    }
}

fn cut(text: &str, part: Part, keep: bool) -> String {
    // 第 n 个字符的字节位置，超出时取末尾。
    let at = |n: usize| text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    let (start, end) = match part {
        Part::First(n) => (0, at(n as usize)),
        Part::Last(n) => {
            let start = match n {
                0 => text.len(),
                n => text.char_indices().rev().nth(n as usize - 1).map_or(0, |(i, _)| i),
            };
            (start, text.len())
        }
        Part::Middle { from, count } => {
            let from = from.max(1) as usize - 1;
            (at(from), at(from.saturating_add(count as usize)))
        }
    };
    if keep { text[start..end].to_owned() } else { format!("{}{}", &text[..start], &text[end..]) }
}

fn is_digit(c: char) -> bool {
    c.is_ascii_digit() || ('０'..='９').contains(&c)
}

fn is_han(c: char) -> bool {
    matches!(c, '〇' | '々' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFF}')
}

fn is_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}')
}

/// 零宽字符等看不见、又会让两段文字对不上的字符。组合表情里的连接符不算。
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200B}' | '\u{2060}' | '\u{FEFF}' | '\u{00AD}')
        || (c.is_control() && !c.is_whitespace())
}

fn filter(text: &str, kinds: Kinds, keep: bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    let digit_at = |i: usize| chars.get(i).copied().is_some_and(is_digit);
    let first = chars.iter().position(|c| !c.is_whitespace());
    chars
        .iter()
        .enumerate()
        .filter(|&(i, &c)| {
            // 数字中间的小数点和最前面的负号是数值的一部分，拆开会把 12.50 变成 1250。
            let number = is_digit(c)
                || (c == '.' && i > 0 && digit_at(i - 1) && digit_at(i + 1))
                || (matches!(c, '-' | '−') && first == Some(i) && digit_at(i + 1));
            let hit = if number {
                kinds.digits
            } else if c.is_whitespace() || is_invisible(c) {
                kinds.spaces
            } else if is_han(c) {
                kinds.han
            } else if c.is_alphabetic() {
                kinds.letters
            } else {
                kinds.symbols
            };
            hit == keep
        })
        .map(|(_, c)| c)
        .collect()
}

fn clean(text: &str, breaks: Breaks, spaces: Spaces) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    // 还没写出的一段空格：原来的第一个字符。
    let mut gap: Option<char> = None;
    while let Some(c) = chars.next() {
        let c = if is_break(c) {
            let untouched = breaks == Breaks::Keep && spaces == Spaces::Keep;
            if c == '\r' && chars.peek() == Some(&'\n') && !untouched {
                // 一对回车换行只算一次，保留时也统一成单元格里用的换行符。
                continue;
            }
            match breaks {
                Breaks::Keep => {
                    // 行尾的空格也是多余的，行首的由下面的 `out` 末尾判断去掉。
                    gap = None;
                    out.push(c);
                    continue;
                }
                Breaks::Remove => continue,
                Breaks::Space => ' ',
            }
        } else {
            c
        };
        if spaces == Spaces::Keep {
            out.push(c);
        } else if c.is_whitespace() {
            gap = gap.or(Some(c));
        } else if !is_invisible(c) {
            if let Some(space) = gap.take()
                && spaces == Spaces::Extra
                && !out.is_empty()
                && !out.ends_with(is_break)
            {
                // 制表符和网页空格换成普通空格，中文全角空格保持原样。
                out.push(if space == '\u{3000}' { space } else { ' ' });
            }
            out.push(c);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    pub row: u32,
    pub col: u32,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Default)]
pub struct TextPlan {
    pub writes: Vec<CellWrite>,
    pub samples: Vec<Sample>,
    /// 处理后没有内容的格数
    pub emptied: usize,
    /// 由数值变成文本的格数
    pub converted: usize,
    /// 适用、但处理后没有变化的格数
    pub same: usize,
    pub formulas: usize,
    /// 没有处理的数值
    pub numbers: usize,
    /// 日期、逻辑值和错误值
    pub others: usize,
    /// 部分文字带单独格式
    pub rich: usize,
    /// 被筛选隐藏的行里的格数
    pub hidden: usize,
}

/// 数值在格子里显示的样子。显示成科学计数、看不全位数时返回 `None`。
fn number_text(sheet: &Sheet, styles: &StyleTable, sys: DateSystem, row: u32, col: u32, n: f64) -> Option<String> {
    let format = &styles.get(sheet.style_of(row, col)).format;
    if crate::style::is_date_format(format) || !n.is_finite() {
        return None;
    }
    let general = format.is_empty() || format == "@" || format.eq_ignore_ascii_case("General");
    if general && n.fract() == 0.0 {
        return (n.abs() < 1e15).then(|| format!("{n:.0}"));
    }
    let text = crate::style::format_value_in(sys, &Value::Number(n), format);
    let shown = !text.is_empty() && !text.starts_with('#') && !(general && text.contains(['E', 'e']));
    shown.then_some(text)
}

/// 算出选区里每格的新内容。`numbers` 为真时，数值按显示的样子处理，结果是文本。
pub fn plan(
    sheet: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    rects: &[(u32, u32, u32, u32)],
    op: &TextOp,
    numbers: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<TextPlan> {
    let mut plan = TextPlan::default();
    let mut seen = HashSet::new();
    let mut scanned = 0usize;
    for &rect in rects {
        ensure!(
            rect.2 < crate::sync::MAX_ROWS && rect.3 < crate::sync::MAX_COLS,
            "选区超出工作表范围"
        );
        for (pos, _) in sheet.iter_rect(rect) {
            scanned += 1;
            if scanned.is_multiple_of(CANCEL_EVERY) {
                ensure!(!cancelled(), "已取消");
            }
            let (row, col) = (pos.row, pos.col);
            if rects.len() > 1 && !seen.insert(pos) {
                continue;
            }
            // 动态数组溢出的格子没有自己的输入，内容归左上角的公式。
            let Some(input) = sheet.authored_input(row, col) else { continue };
            if input.formula.is_none() && matches!(input.value, Value::Empty) {
                continue;
            }
            if sheet.hidden_rows.contains(&row) {
                plan.hidden += 1;
                continue;
            }
            if input.formula.is_some() {
                plan.formulas += 1;
                continue;
            }
            let shown;
            let (before, number) = match &input.value {
                Value::Text(text) => {
                    if sheet.rich.contains_key(&(row, col))
                        || sheet.has_source_character_data(row, col)
                    {
                        plan.rich += 1;
                        continue;
                    }
                    (text.as_ref(), false)
                }
                Value::Number(n) => {
                    if crate::style::is_date_format(&styles.get(sheet.style_of(row, col)).format) {
                        plan.others += 1;
                        continue;
                    }
                    let text =
                        numbers.then(|| number_text(sheet, styles, sys, row, col, *n)).flatten();
                    let Some(text) = text else {
                        plan.numbers += 1;
                        continue;
                    };
                    shown = text;
                    (shown.as_str(), true)
                }
                _ => {
                    plan.others += 1;
                    continue;
                }
            };
            let after = op.apply(before);
            if after == before {
                plan.same += 1;
                continue;
            }
            ensure!(
                after.len() <= MAX_UTF16 || after.encode_utf16().count() <= MAX_UTF16,
                "{} 处理后超过 {MAX_UTF16} 个字符，单元格放不下",
                crate::model::cell_name(row, col)
            );
            if plan.samples.len() < SAMPLES {
                let short = |s: &str| s.chars().take(SAMPLE_CHARS).collect();
                plan.samples.push(Sample { row, col, before: short(before), after: short(&after) });
            }
            plan.converted += usize::from(number && !after.is_empty());
            plan.emptied += usize::from(after.is_empty());
            let cell = if after.is_empty() {
                Cell::default()
            } else {
                Cell { value: Value::text(after), formula: None }
            };
            plan.writes.push(CellWrite::cell(row, col, cell));
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Workbook;

    fn add(prefix: &str, suffix: &str) -> TextOp {
        TextOp::Add { prefix: prefix.into(), suffix: suffix.into() }
    }

    fn kept(kinds: Kinds, text: &str) -> String {
        TextOp::Filter { kinds, keep: true }.apply(text)
    }

    #[test]
    fn cut_counts_characters_and_tolerates_short_text() {
        let text = "甲1乙2😀";
        for (part, keep, want) in [
            (Part::First(2), true, "甲1"),
            (Part::First(2), false, "乙2😀"),
            (Part::Last(2), true, "2😀"),
            (Part::Last(2), false, "甲1乙"),
            (Part::Middle { from: 2, count: 3 }, true, "1乙2"),
            (Part::Middle { from: 2, count: 3 }, false, "甲😀"),
            (Part::First(9), true, text),
            (Part::Last(9), true, text),
            (Part::First(9), false, ""),
            (Part::Last(9), false, ""),
            (Part::Middle { from: 9, count: 3 }, true, ""),
            (Part::Middle { from: 9, count: 3 }, false, text),
            (Part::Middle { from: 4, count: u32::MAX }, true, "2😀"),
            (Part::Middle { from: 0, count: 1 }, true, "甲"),
            (Part::Last(0), true, ""),
            (Part::Last(0), false, text),
        ] {
            assert_eq!(TextOp::Cut { part, keep }.apply(text), want, "{part:?} {keep}");
        }
    }

    #[test]
    fn filter_keeps_decimals_whole_and_splits_every_character_once() {
        let digits = Kinds { digits: true, ..Default::default() };
        for (text, want) in [
            ("金额12.50元", "12.50"),
            ("1,234.50元", "1234.50"),
            (" -50.00元", "-50.00"),
            ("AB-123", "123"),
            ("PZ001", "001"),
            ("第3号.", "3"),
            ("１２３号", "１２３"),
            ("没有", ""),
        ] {
            assert_eq!(kept(digits, text), want, "{text}");
        }
        let drop = TextOp::Filter { kinds: digits, keep: false };
        assert_eq!(drop.apply("金额12.50元"), "金额元", "小数点跟着数字走");
        let text = "张三 Zhang-3，é\u{200B}";
        let one = |f: fn(&mut Kinds)| {
            let mut kinds = Kinds::default();
            f(&mut kinds);
            kept(kinds, text)
        };
        assert_eq!(one(|k| k.han = true), "张三");
        assert_eq!(one(|k| k.letters = true), "Zhangé");
        assert_eq!(one(|k| k.digits = true), "3");
        assert_eq!(one(|k| k.symbols = true), "-，");
        assert_eq!(one(|k| k.spaces = true), " \u{200B}");
    }

    #[test]
    fn clean_handles_line_breaks_spaces_and_invisible_characters() {
        let run = |breaks, spaces, text: &str| TextOp::Clean { breaks, spaces }.apply(text);
        let text = " 甲\u{00A0}\t 乙 \r\n 丙\u{200B}\u{3000} ";
        assert_eq!(run(Breaks::Keep, Spaces::Extra, text), "甲 乙\n丙");
        assert_eq!(run(Breaks::Remove, Spaces::Extra, text), "甲 乙 丙");
        assert_eq!(run(Breaks::Space, Spaces::Extra, text), "甲 乙 丙");
        assert_eq!(run(Breaks::Remove, Spaces::All, text), "甲乙丙");
        assert_eq!(run(Breaks::Keep, Spaces::All, text), "甲乙\n丙");
        assert_eq!(run(Breaks::Remove, Spaces::Keep, "a \r\n b"), "a  b");
        assert_eq!(run(Breaks::Space, Spaces::Keep, "a\r\nb\nc"), "a b c");
        assert_eq!(run(Breaks::Keep, Spaces::Extra, "华　　东"), "华　东");
        assert_eq!(run(Breaks::Keep, Spaces::Extra, " \n "), "\n");
        assert_eq!(run(Breaks::Space, Spaces::Extra, " \n "), "");
    }

    /// 只动直接输入的文本，其余各按原因计数。
    #[test]
    fn plan_touches_only_typed_text_and_explains_the_rest() {
        let mut wb = Workbook::new_blank();
        let mut style = |format: &str| {
            let mut s = wb.styles.get(0).clone();
            s.format = format.into();
            wb.styles.intern(s)
        };
        let (date, zeros, money) = (style("yyyy-mm-dd"), style("0000"), style("#,##0.00"));
        let sh = &mut wb.sheets[0];
        let number = |n| Cell { value: Value::Number(n), formula: None };
        let text = |s: &str| Cell { value: Value::text(s), formula: None };
        sh.set(0, 0, text("001"));
        sh.set(1, 0, number(7.0));
        sh.set_style(1, 0, zeros);
        sh.set(2, 0, number(45000.0));
        sh.set_style(2, 0, date);
        sh.set(3, 0, Cell { value: Value::text("x"), formula: Some("=\"x\"".into()) });
        sh.set(4, 0, text("rich"));
        sh.rich.insert((4, 0), vec![crate::richtext::RichRun::plain("rich")]);
        sh.set(5, 0, Cell { value: Value::Bool(true), formula: None });
        sh.set(6, 0, text("hidden"));
        sh.hidden_rows.insert(6);
        sh.set(7, 0, number(1234.5));
        sh.set_style(7, 0, money);
        sh.set(8, 0, number(1.0e18));
        sh.set(9, 0, number(-1001.0));
        sh.set(10, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(2)&\"s\"".into()) });
        crate::formula::recalc_all_force(&mut wb);
        assert!(wb.sheets[0].spilled.contains(&crate::CellRef::new(11, 0)));

        let run = |numbers| {
            let rects = [(0, 0, 20, 0), (0, 0, 3, 1)];
            let op = add("PZ", "");
            plan(&wb.sheets[0], &wb.styles, wb.date_system, &rects, &op, numbers, &|| false).unwrap()
        };
        let values = |p: &TextPlan| -> Vec<(u32, String)> {
            p.writes.iter().map(|w| (w.row, w.cell.as_ref().unwrap().value.display())).collect()
        };
        let p = run(false);
        assert_eq!(values(&p), [(0, "PZ001".into())]);
        assert_eq!((p.formulas, p.numbers, p.others, p.rich, p.hidden), (2, 4, 2, 1, 1));
        let p = run(true);
        assert_eq!(
            values(&p),
            [
                (0, "PZ001".into()),
                (1, "PZ0007".into()),
                (7, "PZ1,234.50".into()),
                (9, "PZ-1001".into())
            ],
            "数值按显示的样子处理"
        );
        assert_eq!((p.numbers, p.converted), (1, 3), "显示不全的长数字不处理");
    }

    #[test]
    fn plan_reports_empty_unchanged_and_oversized_results() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        for (r, s) in ["甲1", "甲", "2"].into_iter().enumerate() {
            sh.set(r as u32, 0, Cell { value: Value::text(s), formula: None });
        }
        sh.set(3, 0, Cell { value: Value::Number(5.0), formula: None });
        let run = |wb: &Workbook, op: &TextOp, stop: bool| {
            plan(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 0, 9, 0)], op, true, &|| stop)
        };
        let digits = Kinds { digits: true, ..Default::default() };
        let p = run(&wb, &TextOp::Filter { kinds: digits, keep: true }, false).unwrap();
        assert_eq!((p.writes.len(), p.emptied, p.same, p.converted), (2, 1, 2, 0));
        assert_eq!(p.writes[1].cell, Some(Cell::default()), "处理后没有内容的格子清空");
        assert_eq!((p.samples[0].before.as_str(), p.samples[0].after.as_str()), ("甲1", "1"));

        let long = "长".repeat(MAX_UTF16 - 1);
        assert!(run(&wb, &add(&long, ""), false).unwrap_err().to_string().contains("A1"));
        assert_eq!(run(&wb, &add(&"长".repeat(MAX_UTF16 - 2), ""), false).unwrap().writes.len(), 4);
        for r in 0..CANCEL_EVERY as u32 {
            wb.sheets[0].set(r, 1, Cell { value: Value::text("a"), formula: None });
        }
        let all = plan(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 0, 9999, 1)], &add("a", ""), false, &|| true);
        assert!(all.is_err(), "取消后不再继续");
        assert!(add("", "").is_blank() && !add("", "a").is_blank());
        assert!(TextOp::Cut { part: Part::Middle { from: 3, count: 0 }, keep: true }.is_blank());
    }
}
