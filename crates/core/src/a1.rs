//! A1 单元格坐标解析的唯一实现。
//!
//! 所有入口都返回 0 基 `(行, 列)`，并拒绝溢出和超出工作表范围（`XFD1048576`）的坐标。
//! 各调用方对 `$` 的容忍度不同，按需要选择入口。前后空白一律由调用方自行去除。

use crate::sync::{MAX_COLS, MAX_ROWS};

/// `$` 的处理方式。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dollar {
    /// 出现即拒绝。
    Reject,
    /// 只允许列标前、行号前各一个。
    Anchor,
    /// 任意位置都忽略。
    Ignore,
}

/// 解析不带 `$` 的坐标：`"B12"` → `(11, 1)`。
#[inline]
pub fn parse_cell(s: &str) -> Option<(u32, u32)> {
    scan(s.as_bytes(), Dollar::Reject)
}

/// 解析可带绝对引用标记的坐标：`"B12"`、`"$B$12"`、`"B$12"`。
#[inline]
pub fn parse_cell_anchored(s: &str) -> Option<(u32, u32)> {
    scan(s.as_bytes(), Dollar::Anchor)
}

/// 解析坐标并忽略任意位置的 `$`，等价于先删掉全部 `$` 再调用 [`parse_cell`]。
#[inline]
pub fn parse_cell_ignoring_dollar(s: &str) -> Option<(u32, u32)> {
    scan(s.as_bytes(), Dollar::Ignore)
}

#[inline]
fn scan(bytes: &[u8], dollar: Dollar) -> Option<(u32, u32)> {
    let mut i = 0usize;
    let skip_dollars = |i: &mut usize| match dollar {
        Dollar::Reject => {}
        Dollar::Anchor => *i += usize::from(bytes.get(*i) == Some(&b'$')),
        Dollar::Ignore => {
            while bytes.get(*i) == Some(&b'$') {
                *i += 1;
            }
        }
    };

    // 每读一位就检查上界，因此累加值始终远小于 `u32::MAX`。
    let mut col = 0u32;
    skip_dollars(&mut i);
    while let Some(b) = bytes.get(i).filter(|b| b.is_ascii_alphabetic()) {
        col = col * 26 + u32::from(b.to_ascii_uppercase() - b'A' + 1);
        if col > MAX_COLS {
            return None;
        }
        i += 1;
        if dollar == Dollar::Ignore {
            skip_dollars(&mut i);
        }
    }

    let mut row = 0u32;
    if dollar == Dollar::Anchor {
        skip_dollars(&mut i);
    }
    while let Some(b) = bytes.get(i).filter(|b| b.is_ascii_digit()) {
        row = row * 10 + u32::from(b - b'0');
        if row > MAX_ROWS {
            return None;
        }
        i += 1;
        if dollar == Dollar::Ignore {
            skip_dollars(&mut i);
        }
    }

    (i == bytes.len() && col > 0 && row > 0).then(|| (row - 1, col - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [fn(&str) -> Option<(u32, u32)>; 3] =
        [parse_cell, parse_cell_anchored, parse_cell_ignoring_dollar];

    #[test]
    fn a1_parsers_accept_sheet_corners_and_mixed_case() {
        for parse in ALL {
            assert_eq!(parse("A1"), Some((0, 0)));
            assert_eq!(parse("b12"), Some((11, 1)));
            assert_eq!(parse("Aa10"), Some((9, 26)));
            assert_eq!(parse("A007"), Some((6, 0)));
            assert_eq!(parse("XFD1048576"), Some((1_048_575, 16_383)));
        }
    }

    #[test]
    fn a1_parsers_reject_out_of_range_overflow_and_malformed_text() {
        for bad in [
            "", "A", "1", "$", "A0", "XFE1", "AAAA1", "A1048577",
            // 旧实现在正式版里会回绕成合法坐标：2^32 + 1 回绕为第 1 行，
            // MWLQKWW 等于 2^32 + 1，回绕为 A 列。
            "A4294967297", "MWLQKWW1", "ZZZZZZZZZZZZ1", "A99999999999999999999",
            "A1B", "1A", "A+5", "A-1", "A 1", " A1", "A1 ", "A1:B2", "Ａ1", "A１", "中1",
        ] {
            for parse in ALL {
                assert_eq!(parse(bad), None, "{bad:?}");
            }
        }
    }

    #[test]
    fn a1_dollar_tolerance_differs_by_entry() {
        let cases = [
            // (文本, 不带 $, 绝对引用, 忽略 $)
            ("$B$12", None, Some((11, 1)), Some((11, 1))),
            ("B$12", None, Some((11, 1)), Some((11, 1))),
            ("$B12", None, Some((11, 1)), Some((11, 1))),
            ("$$B12", None, None, Some((11, 1))),
            ("B$$12", None, None, Some((11, 1))),
            ("A$A$1$2$", None, None, Some((11, 26))),
            ("$XFE$1", None, None, None),
            ("$A$1048577", None, None, None),
        ];
        for (text, plain, anchored, ignoring) in cases {
            assert_eq!(parse_cell(text), plain, "{text}");
            assert_eq!(parse_cell_anchored(text), anchored, "{text}");
            assert_eq!(parse_cell_ignoring_dollar(text), ignoring, "{text}");
        }
    }

    /// 旧实现会把这些坐标回绕成 A1 或当成表外的合法坐标。
    const BAD_REFS: [&str; 5] = ["A4294967297", "MWLQKWW1", "A1048577", "XFE1", "A0"];

    #[test]
    fn notes_and_threaded_comments_drop_out_of_range_refs() {
        for bad in BAD_REFS {
            let xml = format!(
                r#"<comments><authors><author>甲</author></authors><commentList><comment ref="{bad}" authorId="0"><text><t>坏</t></text></comment><comment ref="$B$2" authorId="0"><text><t>好</t></text></comment></commentList></comments>"#
            );
            let notes = crate::notes::parse_comments(&xml);
            let got: Vec<_> = notes.iter().map(|n| (n.r, n.c, n.text.as_str())).collect();
            assert_eq!(got, [(1, 1, "好")], "{bad}");

            let xml = format!(
                r#"<ThreadedComments><threadedComment ref="{bad}" personId="p" id="1"><text>坏</text></threadedComment><threadedComment ref="B2" personId="p" id="2"><text>好</text></threadedComment></ThreadedComments>"#
            );
            let notes = crate::notes::parse_threaded_comments(&xml, &Default::default());
            let got: Vec<_> = notes.iter().map(|n| (n.r, n.c, n.text.as_str())).collect();
            assert_eq!(got, [(1, 1, "好")], "{bad}");
        }
    }

    #[test]
    fn hyperlinks_and_inline_rich_text_drop_out_of_range_refs() {
        for bad in BAD_REFS {
            let xml = format!(
                r#"<worksheet><hyperlinks><hyperlink ref="{bad}" location="A1"/><hyperlink ref="B2:{bad}" location="A1"/><hyperlink ref="$B$2:C3" location="A1"/></hyperlinks></worksheet>"#
            );
            let links = crate::hyperlinks::parse_sheet(&xml);
            let got: Vec<_> = links.iter().map(|l| (l.r, l.c, l.span)).collect();
            assert_eq!(got, [(1, 1, (1, 1))], "{bad}");

            let cell = |r: &str| {
                format!(r#"<c r="{r}" t="inlineStr"><is><r><rPr><b/></rPr><t>x</t></r></is></c>"#)
            };
            let rich = crate::richtext::inline_cells(&(cell(bad) + &cell("B2")));
            assert_eq!(rich.keys().copied().collect::<Vec<_>>(), [(1, 1)], "{bad}");
        }
    }

    #[test]
    fn range_refs_reject_out_of_range_corners_and_keep_tolerance() {
        for bad in BAD_REFS {
            let range = format!("A1:{bad}");
            assert_eq!(crate::charts::parse_ref_rect(&range), None, "{bad}");
            assert_eq!(crate::charts::parse_ref_rect(bad), None, "{bad}");
            assert_eq!(crate::table::parse_a1(&range), None, "{bad}");
            assert_eq!(crate::arr::parse_a1_range(&range), None, "{bad}");
            assert_eq!(crate::pivot_parse::parse_a1_range(&range), None, "{bad}");
            assert_eq!(crate::cascade_dv::parse_a1_range(&range), None, "{bad}");
        }
        let rect = (0, 1, 3, 2);
        assert_eq!(
            crate::charts::parse_ref_rect("'销售 表'!$B$1 : $C 4"),
            Some((Some("销售 表".into()), rect))
        );
        assert_eq!(crate::table::parse_a1(" $C$4:B1 "), Some(rect));
        for text in ["B1:C4", " $B$1 : $C$4 ", "c4:b1"] {
            assert_eq!(crate::arr::parse_a1_range(text), Some(rect), "{text}");
            assert_eq!(crate::pivot_parse::parse_a1_range(text), Some(rect), "{text}");
            assert_eq!(crate::cascade_dv::parse_a1_range(text), Some(rect), "{text}");
        }
    }

    #[test]
    fn print_names_ignore_out_of_range_refs() {
        let parse = |area: &str, titles: &str| {
            crate::page::parse_defined_names(
                &format!(
                    r#"<workbook><definedNames><definedName name="_xlnm.Print_Area" localSheetId="0">表!{area}</definedName><definedName name="_xlnm.Print_Titles" localSheetId="0">{titles}</definedName></definedNames></workbook>"#
                ),
                0,
            )
        };
        assert_eq!(
            parse("$A$1:$XFD$1048576", "表!$A:$B,表!$1:$1048576"),
            (Some((0, 0, 1_048_575, 16_383)), Some((0, 1_048_575)), Some((0, 1)))
        );
        for bad in BAD_REFS {
            assert_eq!(parse(&format!("$A$1:{bad}"), ""), (None, None, None), "{bad}");
        }
        assert_eq!(parse("$A:$MWLQKWW", "表!$1:$1048577"), (None, None, None));
        assert_eq!(parse("$1:$4294967295", "表!$A:$XFE"), (None, None, None));
    }

    #[test]
    fn cell_styles_skip_bad_refs_instead_of_shifting_them_onto_other_cells() {
        for bad in BAD_REFS {
            let cells = crate::style_theme::parse_cell_styles(&format!(
                r#"<worksheet><sheetData><row r="1"><c r="A1" s="1"/><c r="{bad}" s="9"/><c s="2"/></row></sheetData></worksheet>"#
            ));
            // 省略 `r` 的格子仍接在上一个有效格子后面。
            assert_eq!(
                cells,
                [((0, 0), 1u16), ((0, 1), 2u16)].into_iter().collect(),
                "{bad}"
            );
        }
    }
}
