//! SpreadsheetML character resources used by the Office conversion bridge.
use std::fmt::Write;

use crate::biff_text::{BiffFont, BiffPhonetics, BiffText};
use crate::richtext::RichRun;
use anyhow::{Result, anyhow, ensure};

fn word(bytes: &[u8], offset: usize) -> Result<u16> {
    let value = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| anyhow!("BIFF 字符资源不完整"))?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

// ST_Xstring escapes must be protected before XML escaping. A CR written
// literally would be normalized by XML, including inside xml:space="preserve".
fn xstring(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for (i, ch) in value.char_indices() {
        let tail = &value.as_bytes()[i..];
        if ch == '_'
            && tail.len() >= 7
            && tail[1] == b'x'
            && tail[6] == b'_'
            && tail[2..6].iter().all(u8::is_ascii_hexdigit)
        {
            out.push_str("_x005F_");
        } else {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\t' => out.push_str("&#9;"),
                '\n' => out.push_str("&#10;"),
                '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {
                    write!(out, "_x{:04X}_", ch as u32).unwrap()
                }
                _ => out.push(ch),
            }
        }
    }
    out
}

fn text_element(out: &mut String, value: &str) {
    write!(out, "<t xml:space=\"preserve\">{}</t>", xstring(value)).unwrap();
}

fn vert_align(out: &mut String, align: u16) -> Result<()> {
    let name = match align {
        0 => return Ok(()),
        1 => "superscript",
        2 => "subscript",
        _ => anyhow::bail!("字符的上下标类型 {align} 无法写入 Office 中间文件"),
    };
    write!(out, "<vertAlign val=\"{name}\"/>")?;
    Ok(())
}

fn rgb(out: &mut String, [r, g, b]: [u8; 3]) {
    write!(out, "<color rgb=\"FF{r:02X}{g:02X}{b:02X}\"/>").unwrap();
}

fn source_font(font: &BiffFont, is_run: bool) -> Result<String> {
    let body = &font.body;
    ensure!(body.len() >= 16, "源 FONT 记录不完整");
    let wide = body[15];
    ensure!(
        wide <= 1 && body.len() == 16 + usize::from(body[14]) * (1 + usize::from(wide)),
        "源 FONT 名称长度无效"
    );
    let name: String = if wide == 0 {
        body[16..].iter().copied().map(char::from).collect()
    } else {
        let units = body[16..]
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect::<Vec<_>>();
        String::from_utf16(&units)?
    };
    let tag = if is_run { "rPr" } else { "font" };
    let name_tag = if is_run { "rFont" } else { "name" };
    let mut out = format!("<{tag}><{name_tag} val=\"{}\"/>", xstring(&name));
    // Excel omits these defaults in its style table. Match that form so an
    // existing phonetic font can keep its index across repeated conversions.
    if body[12] != 0 {
        write!(out, "<charset val=\"{}\"/>", body[12])?;
    }
    if body[11] != 0 {
        write!(out, "<family val=\"{}\"/>", body[11])?;
    }
    let weight = word(body, 6)?;
    // SpreadsheetML represents weight with a boolean. The native FONT is
    // serialized separately into the final BIFF stream after conversion.
    if weight >= 700 {
        out.push_str("<b/>");
    }
    let flags = word(body, 2)?;
    for (mask, prop) in [
        (2, "i"),
        (8, "strike"),
        (16, "outline"),
        (32, "shadow"),
        (64, "condense"),
        (128, "extend"),
    ] {
        if flags & mask != 0 {
            write!(out, "<{prop}/>")?;
        }
    }
    if let Some(color) = font.palette_rgb {
        rgb(&mut out, color);
    } else {
        let code = word(body, 4)?;
        match code {
            0 => out.push_str("<color indexed=\"0\"/>"),
            0x51 | 0x7fff if is_run => out.push_str("<color auto=\"1\"/>"),
            0x51 | 0x7fff => {}
            _ => anyhow::bail!("源 FONT 的系统色 {code:#06x} 无法无损写入 Office 中间文件"),
        }
    }
    let twips = word(body, 0)?;
    if twips > 0 {
        write!(out, "<sz val=\"{}\"/>", f64::from(twips) / 20.0)?;
    }
    let underline = match body[10] {
        0 => None,
        1 => Some("single"),
        2 => Some("double"),
        0x21 => Some("singleAccounting"),
        0x22 => Some("doubleAccounting"),
        n => anyhow::bail!("未知 BIFF 字符下划线 {n}"),
    };
    if let Some(val) = underline {
        write!(out, "<u val=\"{val}\"/>")?;
    }
    vert_align(&mut out, word(body, 8)?)?;
    write!(out, "</{tag}>")?;
    Ok(out)
}

pub(super) fn font_element(font: &BiffFont) -> Result<String> {
    source_font(font, false)
}

fn authored_props(out: &mut String, run: &RichRun) -> Result<()> {
    if run.is_plain() {
        return Ok(());
    }
    out.push_str("<rPr>");
    if let Some(name) = &run.font {
        write!(out, "<rFont val=\"{}\"/>", xstring(name))?;
    }
    for (set, prop) in [
        (run.bold, "b"),
        (run.italic, "i"),
        (run.strikethrough, "strike"),
    ] {
        if set {
            write!(out, "<{prop}/>")?;
        }
    }
    if let Some(color) = run.color {
        rgb(out, color);
    }
    if let Some(size) = run.size {
        ensure!(size.is_finite() && size > 0.0, "富文本字号无效");
        write!(out, "<sz val=\"{size}\"/>")?;
    }
    if run.underline {
        out.push_str("<u/>");
    }
    vert_align(out, u16::from(run.vert_align))?;
    out.push_str("</rPr>");
    Ok(())
}

fn raw_run(
    out: &mut String,
    units: &[u16],
    from: u16,
    to: u16,
    font: Option<&BiffFont>,
) -> Result<()> {
    let range = units
        .get(usize::from(from)..usize::from(to))
        .ok_or_else(|| anyhow!("字符字体范围越界"))?;
    if range.is_empty() {
        return Ok(());
    }
    out.push_str("<r>");
    if let Some(font) = font {
        out.push_str(&source_font(font, true)?);
    }
    text_element(out, &String::from_utf16(range)?);
    out.push_str("</r>");
    Ok(())
}

fn guides(out: &mut String, base: &[u16], phonetics: &BiffPhonetics, font_id: u32) -> Result<()> {
    let bytes = &phonetics.bytes;
    let mode = word(bytes, 6)?;
    let count = usize::from(word(bytes, 8)?);
    let chars = usize::from(word(bytes, 10)?);
    let at = 14 + 2 * chars;
    ensure!(
        word(bytes, 0)? == 1
            && usize::from(word(bytes, 2)?) + 4 == bytes.len()
            && chars == usize::from(word(bytes, 12)?)
            && (bytes.len() == at + 6 * count
                || (count == 0 && chars == 0 && bytes.get(at..) == Some(&[0, 0]))),
        "注音扩展记录长度无效"
    );
    let units: Vec<_> = bytes[14..at]
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    let mut previous_end = 0;
    for i in 0..if count == 0 {
        usize::from(chars != 0)
    } else {
        count
    } {
        let pos = at + 6 * i;
        let (first, next, sb, eb) = if count == 0 {
            (0, chars, 0, base.len())
        } else {
            let sb = usize::from(word(bytes, pos + 2)?);
            (
                usize::from(word(bytes, pos)?),
                if i + 1 == count {
                    chars
                } else {
                    usize::from(word(bytes, pos + 6)?)
                },
                sb,
                sb + usize::from(word(bytes, pos + 4)?),
            )
        };
        ensure!(
            (i != 0 || first == 0)
                && sb >= previous_end
                && sb < eb
                && eb <= base.len()
                && first < next,
            "注音对应的文字区间无法无损写入 Office 中间文件"
        );
        let base_range = &base[sb..eb];
        ensure!(
            char::decode_utf16(base_range.iter().copied()).all(|c| c.is_ok()),
            "注音范围截断了原文的 UTF-16 字符"
        );
        let pronunciation = String::from_utf16(
            units
                .get(first..next)
                .ok_or_else(|| anyhow!("注音范围越界"))?,
        )?;
        write!(out, "<rPh sb=\"{sb}\" eb=\"{eb}\">")?;
        text_element(out, &pronunciation);
        out.push_str("</rPh>");
        previous_end = eb;
    }
    let ty = [
        "halfwidthKatakana",
        "fullwidthKatakana",
        "Hiragana",
        "noConversion",
    ][usize::from(mode & 3)];
    let alignment = ["noControl", "left", "center", "distributed"][usize::from((mode >> 2) & 3)];
    write!(
        out,
        "<phoneticPr fontId=\"{font_id}\" type=\"{ty}\" alignment=\"{alignment}\"/>"
    )?;
    Ok(())
}

pub(super) fn inline_string(
    text: &str,
    source: &BiffText,
    current: &[RichRun],
    phonetic_font: Option<u32>,
    normal: &crate::style::CellStyle,
) -> Result<String> {
    let units: Vec<_> = text.encode_utf16().collect();
    ensure!(units.len() <= 32767, "BIFF 单元格字符数超过上限");
    let end = units.len() as u16;
    let mut remaining = text;
    for run in current {
        remaining = remaining
            .strip_prefix(&run.text)
            .ok_or_else(|| anyhow!("富文本各段与单元格文字不一致"))?;
    }
    ensure!(
        current.is_empty() || remaining.is_empty(),
        "富文本各段未覆盖单元格全部文字"
    );
    let mut out = String::from("<is>");
    if !source.runs.is_empty() && source.projection == current {
        raw_run(&mut out, &units, 0, source.runs[0].0, None)?;
        for (i, (start, font)) in source.runs.iter().enumerate() {
            raw_run(
                &mut out,
                &units,
                *start,
                source.runs.get(i + 1).map_or(end, |r| r.0),
                Some(font),
            )?;
        }
    } else {
        let special = source.edited_special_fonts(current, end, normal)?;
        let current = source.split_edited_runs(current)?;
        if special.is_empty() && current.iter().all(RichRun::is_plain) {
            text_element(&mut out, text);
        } else {
            let mut offset = 0;
            let mut special = special.iter().peekable();
            for run in current.iter().filter(|r| !r.text.is_empty()) {
                out.push_str("<r>");
                if let Some((_, _, font)) = special.peek().filter(|(start, _, _)| *start == offset)
                {
                    out.push_str(&source_font(font, true)?);
                    special.next();
                } else {
                    authored_props(&mut out, run)?;
                }
                text_element(&mut out, &run.text);
                out.push_str("</r>");
                offset += run.text.encode_utf16().count() as u16;
            }
            ensure!(special.next().is_none(), "部分源字体未能对应到当前文字范围");
        }
    }
    if let Some(ph) = &source.phonetics {
        guides(
            &mut out,
            &units,
            ph,
            phonetic_font.ok_or_else(|| anyhow!("Office 中间文件缺少注音字体编号"))?,
        )?;
    }
    out.push_str("</is>");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biff_text::TextFonts;

    fn font_body(underline: u8) -> Vec<u8> {
        vec![
            180, 0, 0, 0, 0xff, 0x7f, 0x90, 1, 0, 0, underline, 2, 0x80, 0, 3, 0, b'A', b'&', b'"',
        ]
    }

    #[test]
    fn separate_guides_keep_two_utf16_ranges_and_the_font_id() {
        let base = "🌱日&本";
        let body = font_body(0);
        let mut fonts = TextFonts::default();
        fonts.observe(0x31, &body);
        let bytes: Vec<_> = [
            1,
            28,
            0,
            0x37,
            2,
            3,
            3,
            'に' as u16,
            'ほ' as u16,
            'ん' as u16,
            0,
            2,
            1,
            1,
            4,
            1,
        ]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
        let source = BiffText {
            runs: vec![],
            projection: vec![],
            phonetics: Some(
                BiffPhonetics::read(bytes, &base.encode_utf16().collect::<Vec<_>>(), &mut fonts)
                    .unwrap(),
            ),
        };
        let rendered = inline_string(base, &source, &[], Some(13), &Default::default()).unwrap();
        assert_eq!(
            rendered,
            concat!(
                "<is><t xml:space=\"preserve\">🌱日&amp;本</t>",
                "<rPh sb=\"2\" eb=\"3\"><t xml:space=\"preserve\">に</t></rPh>",
                "<rPh sb=\"4\" eb=\"5\"><t xml:space=\"preserve\">ほん</t></rPh>",
                "<phoneticPr fontId=\"13\" type=\"noConversion\" alignment=\"left\"/></is>"
            )
        );
        assert!(inline_string(base, &source, &[], None, &Default::default()).is_err());
        let styled = [RichRun {
            bold: true,
            ..RichRun::plain(base)
        }];
        let rendered =
            inline_string(base, &source, &styled, Some(13), &Default::default()).unwrap();
        assert!(rendered.contains("<r><rPr><b/></rPr><t"));
        assert_eq!(rendered.matches("<rPh ").count(), 2);
    }

    #[test]
    fn regular_edits_and_double_accounting_source_font_share_a_single_string() {
        let body = font_body(0x22);
        let mut fonts = TextFonts::default();
        fonts.observe(0x31, &body);
        let font = fonts.get(0).unwrap();
        let projection = vec![
            RichRun::plain("🌱"),
            RichRun {
                underline: true,
                ..RichRun::plain("<")
            },
        ];
        let source = BiffText {
            runs: vec![(2, font.clone())],
            phonetics: None,
            projection: projection.clone(),
        };
        let mut edited = projection;
        edited[0].bold = true;
        edited[1].italic = true;
        let xml = inline_string("🌱<", &source, &edited, None, &Default::default()).unwrap();
        assert!(xml.contains("<rPr><b/></rPr>"));
        assert!(xml.contains(
            "<rPr><rFont val=\"A&amp;&quot;\"/><charset val=\"128\"/><family val=\"2\"/><i/>"
        ));
        assert!(
            xml.contains("<u val=\"doubleAccounting\"/></rPr><t xml:space=\"preserve\">&lt;</t>")
        );
        let xml = font_element(&font).unwrap();
        assert!(xml.starts_with("<font><name val=\"A&amp;&quot;\"/>"));
        assert!(xml.contains("<sz val=\"9\"/>"));
        assert!(!xml.contains("<color "));
        assert!(xml.ends_with("<u val=\"doubleAccounting\"/></font>"));
        assert!(inline_string("🌱<X", &source, &edited, None, &Default::default()).is_err());
    }

    #[test]
    fn protects_spreadsheet_escapes_and_projects_weight_for_the_office_intermediate() {
        assert_eq!(
            xstring("_x000D_\r\x01\t&"),
            "_x005F_x000D__x000D__x0001_&#9;&amp;"
        );
        for (weight, bold) in [(650u16, false), (800, true)] {
            let mut body = font_body(2);
            body[6..8].copy_from_slice(&weight.to_le_bytes());
            let mut fonts = TextFonts::default();
            fonts.observe(0x31, &body);
            let source = fonts.get(0).unwrap();
            assert_eq!(font_element(&source).unwrap().contains("<b/>"), bold);
            assert_eq!(word(&source.body, 6).unwrap(), weight);
        }
    }
}
