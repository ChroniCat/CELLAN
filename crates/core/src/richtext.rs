//! 单元格富文本：一格里的多段文字，各自 bold/italic/color/size/font。
//!
//! 存储用 inlineStr（`<is><r>…</r></is>`）：不必动 sharedStrings 索引，
//! Excel 能正常读；缺点是 Excel 自己写的 sharedStrings 富文本目前只按纯文本读入。

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RichRun {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    /// 0 = 正常, 1 = 上标 (superscript), 2 = 下标 (subscript)
    pub vert_align: u8,
    pub color: Option<[u8; 3]>,
    pub size: Option<f32>,
    pub font: Option<String>,
}

impl PartialEq for RichRun {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            text,
            bold,
            italic,
            underline,
            strikethrough,
            vert_align,
            color,
            size,
            font,
        } = self;
        *text == other.text
            && *bold == other.bold
            && *italic == other.italic
            && *underline == other.underline
            && *strikethrough == other.strikethrough
            && *vert_align == other.vert_align
            && *color == other.color
            && match (*size, other.size) {
                (Some(a), Some(b)) => a == b || (a.is_nan() && b.is_nan()),
                (None, None) => true,
                _ => false,
            }
            && *font == other.font
    }
}

impl RichRun {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            vert_align: 0,
            color: None,
            size: None,
            font: None,
        }
    }

    pub fn is_plain(&self) -> bool {
        !self.bold
            && !self.italic
            && !self.underline
            && !self.strikethrough
            && self.vert_align == 0
            && self.color.is_none()
            && self.size.is_none()
            && self.font.as_deref().is_none_or(str::is_empty)
    }
}

/// Effective font point size of a [`CellStyle`] (`style.size == 0.0` means unspecified default 11pt).
#[inline]
pub fn effective_style_size(style: &crate::style::CellStyle) -> f32 {
    if style.size.is_finite() && style.size > 0.0 {
        style.size
    } else {
        11.0
    }
}

/// Resolve a rich-text run against the owning cell's base [`CellStyle`] using OOXML / Excel
/// inheritance semantics:
/// - A run without `<rPr>` (`run.is_plain()`) inherits all font properties from `style`.
/// - A run with explicit `<rPr>` (`!run.is_plain()`) owns its `bold`, `italic`, `underline`,
///   `strikethrough`, and `vert_align` flags (so a non-bold run inside a bold cell stays regular),
///   while omitted `color` / `size` / `font` fall back to `style`.
pub fn resolved_run(run: &RichRun, style: &crate::style::CellStyle) -> RichRun {
    let mut out = run.clone();
    if run.is_plain() {
        out.bold = style.bold;
        out.italic = style.italic;
        out.underline = style.underline || style.double_underline || style.accounting_underline;
        out.strikethrough = style.strikethrough;
        out.vert_align = style.vert_align;
    }
    if out.color.is_none() {
        out.color = Some(style.color);
    }
    if out.size.is_none() {
        out.size = Some(effective_style_size(style));
    }
    if out.font.as_deref().is_none_or(str::is_empty) {
        out.font = Some(style.font.clone());
    }
    out
}

/// Whether a cell's base style carries any boolean/vertical-align font flag that an empty `<rPr>`
/// (`RichRun::is_plain`) would implicitly inherit.
#[inline]
pub fn style_has_inheritable_flags(style: &crate::style::CellStyle) -> bool {
    style.bold
        || style.italic
        || style.underline
        || style.double_underline
        || style.accounting_underline
        || style.strikethrough
        || style.vert_align != 0
}

/// Materialize a starting [`RichRun`] from a cell's [`CellStyle`] when beginning partial rich-text
/// formatting. Default cells stay `RichRun::plain`; styled cells preserve all base attributes and
/// materialize `size` whenever boolean flags exist so clearing a flag on part of the text still
/// produces an explicit `<rPr>` in OOXML instead of falling back to `is_plain()` inheritance.
pub fn base_run_from_style(
    text: impl Into<String>,
    style: &crate::style::CellStyle,
) -> RichRun {
    let default_st = crate::style::CellStyle::default_dark();
    let has_flags = style_has_inheritable_flags(style);
    let eff_size = effective_style_size(style);
    let color = (style.color != default_st.color).then_some(style.color);
    let font = (!style.font.is_empty()).then(|| style.font.clone());
    let size = if has_flags || (eff_size - default_st.size).abs() > 0.01 {
        Some(eff_size)
    } else {
        None
    };
    RichRun {
        text: text.into(),
        bold: style.bold,
        italic: style.italic,
        underline: style.underline || style.double_underline || style.accounting_underline,
        strikethrough: style.strikethrough,
        vert_align: style.vert_align,
        color,
        size,
        font,
    }
}

/// Ensure a run remains non-plain (`!run.is_plain()`) when `style` carries inheritable boolean
/// flags, so clearing e.g. `bold` on part of a bold cell persists explicitly through OOXML and
/// renders un-bolded instead of inheriting `style.bold`.
pub fn ensure_explicit_against_style(run: &mut RichRun, style: &crate::style::CellStyle) {
    if run.is_plain() && style_has_inheritable_flags(style) {
        run.size = Some(effective_style_size(style));
    }
}

/// True when every run resolves identically to the owning cell's base [`CellStyle`], meaning
/// storing `Sheet.rich` is redundant.
pub fn runs_match_cell_style(runs: &[RichRun], style: &crate::style::CellStyle) -> bool {
    let base = resolved_run(&RichRun::plain(""), style);
    runs.iter().all(|r| {
        let rr = resolved_run(r, style);
        rr.bold == base.bold
            && rr.italic == base.italic
            && rr.underline == base.underline
            && rr.strikethrough == base.strikethrough
            && rr.vert_align == base.vert_align
            && rr.color == base.color
            && rr.size.zip(base.size).is_none_or(|(a, b)| (a - b).abs() <= 0.01)
            && rr.font == base.font
    })
}

pub fn runs_text(runs: &[RichRun]) -> String {
    runs.iter().map(|r| r.text.as_str()).collect()
}

/// Slice rich-text runs to the UTF-8 byte range `[start_byte, end_byte)` of `text`.
/// Returns `None` if `runs` does not concatenate to `text` or the byte bounds are invalid.
pub fn slice_runs_bytes(
    runs: &[RichRun],
    text: &str,
    start_byte: usize,
    end_byte: usize,
) -> Option<Vec<RichRun>> {
    if start_byte > end_byte
        || end_byte > text.len()
        || !text.is_char_boundary(start_byte)
        || !text.is_char_boundary(end_byte)
    {
        return None;
    }
    let mut remaining = text;
    for run in runs {
        remaining = remaining.strip_prefix(run.text.as_str())?;
    }
    if !remaining.is_empty() {
        return None;
    }
    if start_byte == end_byte {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(runs.len());
    let mut cursor = 0usize;
    for run in runs {
        let run_start = cursor;
        let run_end = cursor + run.text.len();
        cursor = run_end;
        let lo = run_start.max(start_byte);
        let hi = run_end.min(end_byte);
        if lo < hi {
            let piece = &run.text[(lo - run_start)..(hi - run_start)];
            out.push(RichRun {
                text: piece.to_owned(),
                font: run.font.clone(),
                size: run.size,
                bold: run.bold,
                italic: run.italic,
                underline: run.underline,
                strikethrough: run.strikethrough,
                vert_align: run.vert_align,
                color: run.color,
            });
        }
    }
    Some(out)
}

/// Trim leading and trailing whitespace from rich-text runs while preserving character-level
/// formatting on the remaining text. Returns `None` when the trimmed text is empty or every
/// remaining run resolves identically to the owning cell's base style.
pub fn trim_runs_whitespace(
    runs: &[RichRun],
    text: &str,
    style: &crate::style::CellStyle,
) -> Option<Vec<RichRun>> {
    let start = text.len() - text.trim_start().len();
    let end = text.trim_end().len();
    if start >= end {
        return None;
    }
    let out = slice_runs_bytes(runs, text, start, end)?;
    if out.is_empty() || out.iter().all(RichRun::is_plain) || runs_match_cell_style(&out, style) {
        None
    } else {
        Some(out)
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn color_hex(c: [u8; 3]) -> String {
    format!("FF{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

/// 生成 `<is>…</is>`（不含外层 c 元素）
pub fn runs_to_inline(runs: &[RichRun]) -> String {
    if runs.iter().all(|r| r.is_plain()) {
        // 全普通时写一个 <t> 就够，省字节
        return format!("<is><t xml:space=\"preserve\">{}</t></is>", esc(&runs_text(runs)));
    }
    let mut out = String::from("<is>");
    for r in runs {
        out.push_str("<r>");
        let mut props = String::new();
        // Follow ECMA-376 CT_RPrElt child order: rFont, b, i, strike, color, sz, u, vertAlign.
        if let Some(f) = r.font.as_deref().filter(|f| !f.is_empty()) {
            props.push_str(&format!("<rFont val=\"{}\"/>", esc(f).replace('"', "&quot;")));
        }
        if r.bold {
            props.push_str("<b/>");
        }
        if r.italic {
            props.push_str("<i/>");
        }
        if r.strikethrough {
            props.push_str("<strike/>");
        }
        if let Some(c) = r.color {
            props.push_str(&format!("<color rgb=\"{}\"/>", color_hex(c)));
        }
        if let Some(sz) = r.size.filter(|v| v.is_finite() && *v > 0.0) {
            props.push_str(&format!("<sz val=\"{sz}\"/>"));
        }
        if r.underline {
            props.push_str("<u/>");
        }
        match r.vert_align {
            1 => props.push_str("<vertAlign val=\"superscript\"/>"),
            2 => props.push_str("<vertAlign val=\"subscript\"/>"),
            _ => {}
        }
        if !props.is_empty() {
            out.push_str(&format!("<rPr>{props}</rPr>"));
        }
        out.push_str(&format!("<t xml:space=\"preserve\">{}</t></r>", esc(&r.text)));
    }
    out.push_str("</is>");
    out
}

/// 从 `<is>…</is>` 片段解析 runs（容错：解析不了的段按纯文本并入上一段）
pub fn parse_inline(xml: &str) -> Option<Vec<RichRun>> {
    let start = xml.find("<is")?;
    let end = xml.rfind("</is>")? + 5;
    let body = &xml[start..end];
    let mut runs: Vec<RichRun> = Vec::new();
    let mut from = 0usize;
    while let Some(i) = body[from..].find("<r>") {
        let i = from + i;
        let Some(j) = body[i..].find("</r>").map(|e| i + e + 4) else {
            break;
        };
        let seg = &body[i..j];
        let props = seg.find("<rPr>").and_then(|p| seg[p..].find("</rPr>").map(|e| (p, p + e)));
        let (bold, italic, underline, strikethrough, vert_align, color, size, font) = match props {
            Some((a, b)) => {
                let pr = &seg[a..b];
                let color = pr
                    .find("<color rgb=\"")
                    .and_then(|p| {
                        let rest = &pr[p + 12..];
                        let q = rest.find('"')?;
                        let hex = &rest[..q];
                        let rgb = hex.get(hex.len().checked_sub(6)?..)?;
                        let r = u8::from_str_radix(&rgb[0..2], 16).ok()?;
                        let g = u8::from_str_radix(&rgb[2..4], 16).ok()?;
                        let b2 = u8::from_str_radix(&rgb[4..6], 16).ok()?;
                        Some([r, g, b2])
                    });
                let size = pr.find("<sz val=\"").and_then(|p| {
                    let rest = &pr[p + 9..];
                    let q = rest.find('"')?;
                    rest[..q].parse::<f32>().ok()
                });
                let font = pr.find("<rFont val=\"").and_then(|p| {
                    let rest = &pr[p + 12..];
                    let q = rest.find('"')?;
                    Some(unescape(&rest[..q]))
                });
                let underline = pr.contains("<u/>")
                    || (pr.contains("<u ") && !pr.contains("<u val=\"none\""));
                let strikethrough = pr.contains("<strike/>") || pr.contains("<strike val=\"1\"");
                let vert_align = if pr.contains("<vertAlign val=\"superscript\"") {
                    1u8
                } else if pr.contains("<vertAlign val=\"subscript\"") {
                    2u8
                } else {
                    0u8
                };
                (
                    pr.contains("<b/>") || pr.contains("<b val=\"1\""),
                    pr.contains("<i/>") || pr.contains("<i val=\"1\""),
                    underline,
                    strikethrough,
                    vert_align,
                    color,
                    size,
                    font,
                )
            }
            None => (false, false, false, false, 0, None, None, None),
        };
        let text = seg
            .find("<t")
            .and_then(|p| {
                let gt = seg[p..].find('>')? + p + 1;
                let lt = seg[gt..].find("</t>")? + gt;
                Some(unescape(&seg[gt..lt]))
            })
            .unwrap_or_default();
        if !text.is_empty() {
            runs.push(RichRun {
                text,
                bold,
                italic,
                underline,
                strikethrough,
                vert_align,
                color,
                size,
                font,
            });
        }
        from = j;
    }
    if runs.is_empty() {
        // 只有一个 <t>
        let text = body
            .find("<t")
            .and_then(|p| {
                let gt = body[p..].find('>')? + p + 1;
                let lt = body[gt..].find("</t>")? + gt;
                Some(unescape(&body[gt..lt]))
            })
            .unwrap_or_default();
        if text.is_empty() {
            return None;
        }
        return Some(vec![RichRun::plain(text)]);
    }
    Some(runs)
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// 解析 sharedStrings.xml：返回 (整段文字, runs) 列表。
/// Excel 自己的富文本都在这里，加载时按文字回填 `Sheet.rich`。
pub fn sst_runs(xml: &str) -> Vec<(String, Vec<RichRun>)> {
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find("<si") {
        let i = from + rel;
        // <si> 或 <si ...>，排除 <silly
        let after = xml[i + 3..].chars().next();
        if !matches!(after, Some('>') | Some(' ') | Some('/')) {
            from = i + 3;
            continue;
        }
        let Some(close) = xml[i..].find("</si>").map(|e| i + e + 5) else {
            break;
        };
        let body = &xml[i + 3..close - 5];
        let wrapped = format!("<is>{body}</is>");
        if let Some(runs) = parse_inline(&wrapped) {
            let text = runs_text(&runs);
            if !text.is_empty() {
                out.push((text, runs));
            }
        }
        from = close;
    }
    out
}

#[cfg(test)]
mod sst_tests {
    use super::*;

    #[test]
    fn parses_shared_string_runs() {
        let xml = r#"<sst count="1"><si><r><rPr><b/><color rgb="FFFF0000"/><sz val="14"/><rFont val="黑体"/></rPr><t>加粗</t></r><r><t xml:space="preserve">普通</t></r></si></sst>"#;
        let all = sst_runs(xml);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, "加粗普通");
        assert_eq!(all[0].1.len(), 2);
        assert!(all[0].1[0].bold);
        assert_eq!(all[0].1[0].color, Some([255, 0, 0]));
        assert_eq!(all[0].1[0].font.as_deref(), Some("黑体"));
        assert!(!all[0].1[1].bold);
    }

    #[test]
    fn plain_shared_string_is_single_run() {
        let xml = r#"<sst><si><t>纯文本</t></si></sst>"#;
        let all = sst_runs(xml);
        assert_eq!(all[0].0, "纯文本");
        assert!(all[0].1.iter().all(|r| r.is_plain()));
    }
}

/// 把工作表 XML 里指定单元格改成 inlineStr 富文本。
/// 只处理 `<c r="A1" ...>…</c>` 或自闭合的 `<c r="A1" .../>`。
pub fn patch_sheet_rich(
    xml: &str,
    cells: &std::collections::HashMap<(u32, u32), Vec<RichRun>>,
) -> String {
    let mut out = xml.to_string();
    for ((r, c), runs) in cells.iter() {
        if runs.is_empty() {
            continue;
        }
        let name = crate::model::cell_name(*r, *c);
        let pat = format!("<c r=\"{name}\"");
        let Some(i) = out.find(&pat) else { continue };
        // 找该 c 元素的结束
        let Some(gt) = out[i..].find('>').map(|e| i + e) else {
            continue;
        };
        let self_closing = out[i..=gt].ends_with("/>");
        let end = if self_closing {
            gt + 1
        } else {
            match out[gt..].find("</c>") {
                Some(e) => gt + e + 4,
                None => continue,
            }
        };
        let open = &out[i..=gt];
        // 保留原有样式属性 s="…"，去掉 t=… 和内容
        let mut attrs = String::new();
        if let Some(sp) = open.find(" s=\"") {
            let rest = &open[sp + 4..];
            if let Some(q) = rest.find('"') {
                attrs.push_str(" s=\"");
                attrs.push_str(&rest[..q]);
                attrs.push('"');
            }
        }
        let new = format!(
            "<c r=\"{name}\"{attrs} t=\"inlineStr\">{}</c>",
            runs_to_inline(runs)
        );
        out.replace_range(i..end, &new);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_roundtrip() {
        let runs = vec![
            RichRun {
                text: "Hello ".into(),
                bold: true,
                italic: false,
                underline: false,
                strikethrough: false,
                vert_align: 0,
                color: Some([255, 0, 0]),
                size: Some(14.0),
                font: None,
            },
            RichRun::plain("world"),
        ];
        let xml = runs_to_inline(&runs);
        assert!(xml.contains("<b/>"));
        assert!(xml.contains("FFFF0000"));
        let back = parse_inline(&xml).expect("应能解析");
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].text, "Hello ");
        assert!(back[0].bold);
        assert_eq!(back[0].color, Some([255, 0, 0]));
        assert_eq!(back[1].text, "world");
    }

    #[test]
    fn patch_replaces_cell_and_keeps_style() {
        let mut map = std::collections::HashMap::new();
        map.insert((0, 0), vec![RichRun::plain("hi")]);
        let xml = r#"<sheetData><row r="1"><c r="A1" s="3"><v>1</v></c><c r="B1"/></row></sheetData>"#;
        let out = patch_sheet_rich(xml, &map);
        assert!(out.contains(r#"<c r="A1" s="3" t="inlineStr"><is><t xml:space="preserve">hi</t></is>"#));
        assert!(out.contains("<c r=\"B1\"/>"));
    }

    #[test]
    fn resolved_run_and_base_run_preserve_partial_unbold_and_mixed_fonts_across_xlsx_roundtrip() {
        use crate::model::{Cell, Value, Workbook};
        use crate::style::CellStyle;

        // 1. Styled cell (bold/italic/underline/strikethrough/16pt/宋体/red): partially override second half.
        let styled = CellStyle {
            bold: true,
            italic: true,
            underline: true,
            strikethrough: true,
            size: 16.0,
            font: "宋体".into(),
            color: [200, 0, 0],
            ..CellStyle::default()
        };
        let mut runs1 = vec![base_run_from_style("第一段第二段", &styled)];
        assert!(runs_match_cell_style(&runs1, &styled));
        apply_range(&mut runs1, 3, 6, &|r| {
            r.bold = false;
            r.italic = false;
            r.underline = false;
            r.strikethrough = false;
            r.font = Some("黑体".into());
            r.size = Some(10.0);
            r.color = Some([0, 0, 255]);
            ensure_explicit_against_style(r, &styled);
        });
        assert!(!runs_match_cell_style(&runs1, &styled));
        assert_eq!(runs1.len(), 2);
        let r0 = resolved_run(&runs1[0], &styled);
        let r1 = resolved_run(&runs1[1], &styled);
        assert!(r0.bold && r0.italic && r0.underline && r0.strikethrough);
        assert_eq!(r0.size, Some(16.0));
        assert_eq!(r0.font.as_deref(), Some("宋体"));
        assert_eq!(r0.color, Some([200, 0, 0]));
        assert!(!r1.bold && !r1.italic && !r1.underline && !r1.strikethrough);
        assert_eq!(r1.size, Some(10.0));
        assert_eq!(r1.font.as_deref(), Some("黑体"));
        assert_eq!(r1.color, Some([0, 0, 255]));

        // 2. Bold-only default-size cell: clearing bold on part must stay explicit (<rPr><sz .../></rPr>).
        let bold_only = CellStyle {
            bold: true,
            ..CellStyle::default()
        };
        let mut runs2 = vec![base_run_from_style("加粗普通", &bold_only)];
        apply_range(&mut runs2, 2, 4, &|r| {
            r.bold = false;
            ensure_explicit_against_style(r, &bold_only);
        });
        assert_eq!(runs2.len(), 2);
        assert!(!runs2[1].is_plain(), "un-bolded run must emit <rPr> to avoid inheriting cell bold");
        let xml2 = runs_to_inline(&runs2);
        assert!(xml2.contains("<rPr><sz val=\"11\"/></rPr>"), "unexpected xml: {xml2}");
        let back2 = parse_inline(&xml2).expect("parse inline back");
        assert_eq!(back2.len(), 2);
        assert!(resolved_run(&back2[0], &bold_only).bold);
        assert!(!resolved_run(&back2[1], &bold_only).bold);

        // 3. Empty font must not emit <rFont val=""/> and <rPr> child order must follow ECMA-376.
        let ordered_runs = vec![
            RichRun {
                text: "序".into(),
                bold: true,
                italic: true,
                underline: true,
                strikethrough: true,
                vert_align: 1,
                color: Some([0x12, 0x34, 0x56]),
                size: Some(18.0),
                font: Some("楷体".into()),
            },
            RichRun {
                text: "空".into(),
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                vert_align: 0,
                color: None,
                size: Some(12.0),
                font: Some(String::new()),
            },
        ];
        let ordered_xml = runs_to_inline(&ordered_runs);
        assert!(!ordered_xml.contains("<rFont val=\"\"/>"), "empty rFont must be omitted: {ordered_xml}");
        let idx_font = ordered_xml.find("<rFont").unwrap();
        let idx_b = ordered_xml.find("<b/>").unwrap();
        let idx_i = ordered_xml.find("<i/>").unwrap();
        let idx_strike = ordered_xml.find("<strike/>").unwrap();
        let idx_color = ordered_xml.find("<color").unwrap();
        let idx_sz = ordered_xml.find("<sz").unwrap();
        let idx_u = ordered_xml.find("<u/>").unwrap();
        let idx_va = ordered_xml.find("<vertAlign").unwrap();
        assert!(
            idx_font < idx_b
                && idx_b < idx_i
                && idx_i < idx_strike
                && idx_strike < idx_color
                && idx_color < idx_sz
                && idx_sz < idx_u
                && idx_u < idx_va,
            "invalid ECMA-376 rPr child order: {ordered_xml}"
        );

        // 4. Full XLSX save/load roundtrip preserves partial un-bold & mixed fonts without unifying.
        let mut wb = Workbook::new_blank();
        let sid1 = wb.styles.intern(styled.clone());
        let sid2 = wb.styles.intern(bold_only.clone());
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("第一段第二段".into()), formula: None });
            sh.set_style(0, 0, sid1);
            sh.rich.insert((0, 0), runs1);
            sh.set(1, 0, Cell { value: Value::Text("加粗普通".into()), formula: None });
            sh.set_style(1, 0, sid2);
            sh.rich.insert((1, 0), runs2);
        }
        let path = std::env::temp_dir().join(format!(
            "cellan_richtext_roundtrip_{}_{}.xlsx",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        crate::xlsx::save(&path, &wb).expect("save xlsx");
        let loaded = crate::xlsx::load(&path).expect("load xlsx");
        let sh = loaded.sheet(0);
        let st_a1 = loaded.styles.get(sh.style_of(0, 0));
        let st_a2 = loaded.styles.get(sh.style_of(1, 0));
        let got1 = sh.rich.get(&(0, 0)).expect("A1 rich runs after roundtrip");
        assert_eq!(got1.len(), 2);
        let lr0 = resolved_run(&got1[0], st_a1);
        let lr1 = resolved_run(&got1[1], st_a1);
        assert!(lr0.bold && lr0.italic && lr0.underline && lr0.strikethrough);
        assert_eq!(lr0.size, Some(16.0));
        assert_eq!(lr0.font.as_deref(), Some("宋体"));
        assert_eq!(lr0.color, Some([200, 0, 0]));
        assert!(!lr1.bold && !lr1.italic && !lr1.underline && !lr1.strikethrough);
        assert_eq!(lr1.size, Some(10.0));
        assert_eq!(lr1.font.as_deref(), Some("黑体"));
        assert_eq!(lr1.color, Some([0, 0, 255]));

        let got2 = sh.rich.get(&(1, 0)).expect("A2 rich runs after roundtrip");
        assert_eq!(got2.len(), 2);
        assert!(resolved_run(&got2[0], st_a2).bold);
        assert!(!resolved_run(&got2[1], st_a2).bold);
    }
}

fn parse_a1(s: &str) -> Option<(u32, u32)> {
    let mut c = 0u32;
    let mut i = 0usize;
    let bytes = s.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        c = c * 26 + (bytes[i].to_ascii_uppercase() - b'A' + 1) as u32;
        i += 1;
    }
    if i == 0 || i == bytes.len() {
        return None;
    }
    let r = s[i..].parse::<u32>().ok()?;
    if r == 0 {
        return None;
    }
    Some((r - 1, c - 1))
}

/// 从工作表 XML 里取出所有 inlineStr 富文本单元格
pub fn inline_cells(xml: &str) -> std::collections::HashMap<(u32, u32), Vec<RichRun>> {
    let mut out = std::collections::HashMap::new();
    let mut from = 0usize;
    while let Some(i) = xml[from..].find("<c r=\"") {
        let i = from + i;
        let rest = &xml[i + 6..];
        let Some(q) = rest.find('"') else { break };
        let name = &rest[..q];
        let Some((r, c)) = parse_a1(name) else {
            from = i + 6;
            continue;
        };
        let Some(gt) = xml[i..].find('>').map(|e| i + e) else { break };
        let open = &xml[i..=gt];
        if !open.contains("t=\"inlineStr\"") {
            from = gt;
            continue;
        }
        let Some(end) = xml[gt..].find("</c>").map(|e| gt + e + 4) else { break };
        let body = &xml[gt..end];
        if let Some(pos) = body.find("<is") {
            if let Some(runs) = parse_inline(&body[pos..]) {
                if !runs.is_empty() {
                    out.insert((r, c), runs);
                }
            }
        }
        from = end;
    }
    out
}

/// Replace a character range and retain formatting on both sides. The caller can
/// supply the style of a just-deleted selection when an editor sends delete and
/// insert as two events. Returns that style without retaining the deleted text.
pub fn splice_runs(
    runs: &mut Vec<RichRun>, range: std::ops::Range<usize>, text: &str, style: Option<&RichRun>,
) -> Option<RichRun> {
    let mut output = Vec::new();
    let mut removed = None;
    let mut left = None;
    let mut position = 0;
    let mut insertion = None;
    for run in std::mem::take(runs) {
        let count = run.text.chars().count();
        let end = position + count;
        if end <= range.start {
            output.push(run);
        } else {
            if insertion.is_none() {
                let prefix: String = run.text.chars().take(range.start.saturating_sub(position)).collect();
                if !prefix.is_empty() { output.push(RichRun { text: prefix, ..run.clone() }); }
                left = output.last().or(Some(&run)).map(|r| RichRun { text: String::new(), ..r.clone() });
                insertion = Some(output.len());
            }
            if range.start < range.end && position < range.end && removed.is_none() {
                removed = Some(RichRun { text: String::new(), ..run.clone() });
            }
            if position >= range.end {
                output.push(run);
            } else if end > range.end {
                let suffix = run.text.chars().skip(range.end - position).collect();
                output.push(RichRun { text: suffix, ..run });
            }
        }
        position = end;
    }
    if !text.is_empty() {
        let at = insertion.unwrap_or(output.len());
        let mut run = style.or(removed.as_ref()).or(left.as_ref()).or(output.last()).cloned()
            .unwrap_or_else(|| RichRun::plain(""));
        run.text = text.to_owned();
        output.insert(at, run);
    }
    *runs = coalesce_runs(output);
    removed
}

/// 对字符区间 [start, end) 套格式；区间会切开 run 边界
pub fn apply_range(runs: &mut Vec<RichRun>, start: usize, end: usize, f: &dyn Fn(&mut RichRun)) {
    if start >= end {
        return;
    }
    let mut out: Vec<RichRun> = Vec::new();
    let mut pos = 0usize;
    for run in runs.drain(..) {
        let len = run.text.chars().count();
        let (a, b) = (pos, pos + len);
        pos = b;
        if b <= start || a >= end {
            out.push(run);
            continue;
        }
        let cut_a = start.saturating_sub(a);
        let cut_b = (end.min(b)) - a;
        let chars: Vec<char> = run.text.chars().collect();
        if cut_a > 0 {
            out.push(RichRun {
                text: chars[..cut_a].iter().collect(),
                ..run.clone()
            });
        }
        let mut mid = run.clone();
        mid.text = chars[cut_a..cut_b].iter().collect();
        f(&mut mid);
        if !mid.text.is_empty() {
            out.push(mid);
        }
        if cut_b < chars.len() {
            out.push(RichRun {
                text: chars[cut_b..].iter().collect(),
                ..run
            });
        }
    }
    *runs = coalesce_runs(out);
}

fn coalesce_runs(out: Vec<RichRun>) -> Vec<RichRun> {
    let mut merged: Vec<RichRun> = Vec::new();
    for r in out {
        if let Some(last) = merged.last_mut() {
            let same = last.bold == r.bold
                && last.italic == r.italic
                && last.underline == r.underline
                && last.strikethrough == r.strikethrough
                && last.vert_align == r.vert_align
                && last.color == r.color
                && last.size == r.size
                && last.font == r.font;
            if same {
                last.text.push_str(&r.text);
                continue;
            }
        }
        merged.push(r);
    }
    merged
}

#[cfg(test)]
mod range_tests {
    use super::*;

    #[test]
    fn formats_only_the_selection() {
        let mut runs = vec![RichRun::plain("abcdef")];
        apply_range(&mut runs, 2, 4, &|r| r.bold = true);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].text, "ab");
        assert_eq!(runs[1].text, "cd");
        assert!(runs[1].bold);
        assert_eq!(runs[2].text, "ef");
        assert!(!runs[2].bold);
    }

    #[test]
    fn slice_runs_bytes_and_trim_runs_whitespace_preserve_character_styles() {
        let default_style = crate::style::CellStyle::default_dark();
        let text = " \u{3000}华🌱东\u{00a0} ";
        let runs = vec![
            RichRun::plain(" \u{3000}"),
            RichRun {
                bold: true,
                ..RichRun::plain("华🌱")
            },
            RichRun {
                color: Some([200, 20, 20]),
                ..RichRun::plain("东\u{00a0} ")
            },
        ];
        let trimmed = trim_runs_whitespace(&runs, text, &default_style).unwrap();
        assert_eq!(runs_text(&trimmed), "华🌱东");
        assert_eq!(trimmed.len(), 2);
        assert!(trimmed[0].bold && trimmed[0].text == "华🌱");
        assert_eq!(trimmed[1].color, Some([200, 20, 20]));
        assert_eq!(trimmed[1].text, "东");

        // Uniform single-run matching the owning cell's base style collapses to None.
        let mut styled = default_style.clone();
        styled.font = "宋体".into();
        styled.size = 11.0;
        let redundant = vec![RichRun {
            font: Some("宋体".into()),
            size: Some(11.0),
            ..RichRun::plain("  科目  ")
        }];
        assert!(trim_runs_whitespace(&redundant, "  科目  ", &styled).is_none());
        // Against a cell style with a different font, the run's explicit font is preserved.
        let kept = trim_runs_whitespace(&redundant, "  科目  ", &default_style).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].text, "科目");
        assert_eq!(kept[0].font.as_deref(), Some("宋体"));

        // Whitespace-only rich text and mismatched runs return None without panicking.
        let only_ws = vec![RichRun {
            bold: true,
            ..RichRun::plain(" \u{3000} ")
        }];
        assert!(trim_runs_whitespace(&only_ws, " \u{3000} ", &default_style).is_none());
        assert!(trim_runs_whitespace(&runs, "different", &default_style).is_none());
    }
}
