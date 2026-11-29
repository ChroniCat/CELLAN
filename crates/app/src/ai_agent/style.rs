use super::*;

pub(super) fn ai_style_modifier(
    args: &JsonValue,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
) -> Result<impl Fn(&mut sheetcore::style::CellStyle, u32, u32) + use<>, (String, JsonValue)> {
    let bold = args.get("bold").and_then(|v| v.as_bool());
    let italic = args.get("italic").and_then(|v| v.as_bool());
    let (clear_fill, fill_rgb) = match args.get("fill_hex") {
        None => (false, None),
        Some(v) if v.is_null() => (true, None),
        Some(v) => match v.as_str().and_then(parse_hex_rgb) {
            Some(rgb) => (false, Some(rgb)),
            None => {
                return Err((
                    "设置样式失败".into(),
                    json!({"ok": false, "error": "fill_hex 格式无效，应为 #RRGGBB 或 null"}),
                ));
            }
        },
    };
    let font_rgb = match args.get("font_hex") {
        None => None,
        Some(v) if v.is_null() => None,
        Some(v) => match v.as_str().and_then(parse_hex_rgb) {
            Some(rgb) => Some(rgb),
            None => {
                return Err((
                    "设置样式失败".into(),
                    json!({"ok": false, "error": "font_hex 格式无效，应为 #RRGGBB"}),
                ));
            }
        },
    };
    let halign = match args.get("halign") {
        None => None,
        Some(v) if v.is_null() => None,
        Some(v) => match v.as_str() {
            Some("left") => Some(1u8),
            Some("center") => Some(2),
            Some("right") => Some(3),
            _ => {
                return Err((
                    "设置样式失败".into(),
                    json!({"ok": false, "error": "halign 无效，应为 left / center / right"}),
                ));
            }
        },
    };
    let format = args
        .get("format")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let borders = match args.get("borders") {
        None => None,
        Some(v) if v.is_null() => None,
        Some(v) => match v.as_str() {
            Some(m @ ("all" | "outer" | "none")) => Some(m.to_string()),
            _ => {
                return Err((
                    "设置样式失败".into(),
                    json!({"ok": false, "error": "borders 无效，应为 all / outer / none"}),
                ));
            }
        },
    };
    if borders.as_deref() == Some("outer")
        && ((r1 == 0 && r2 >= 1_000_000) || (c1 == 0 && c2 >= 16_000))
    {
        return Err((
            "设置样式失败".into(),
            json!({"ok": false, "error": "整行或整列不支持 outer 边框，请指定具体单元格区域"}),
        ));
    }

    Ok(
        move |st: &mut sheetcore::style::CellStyle, r: u32, c: u32| {
            if let Some(b) = bold {
                st.bold = b;
            }
            if let Some(it) = italic {
                st.italic = it;
            }
            if clear_fill {
                st.fill = None;
            } else if let Some(rgb) = fill_rgb {
                st.fill = Some(rgb);
            }
            if let Some(rgb) = font_rgb {
                st.color = rgb;
            }
            if let Some(ha) = halign {
                st.halign = ha;
            }
            if let Some(ref fmt) = format {
                st.format = fmt.clone();
            }
            if let Some(ref bmode) = borders {
                let bd = sheetcore::style::Border {
                    style: 1,
                    color: [0, 0, 0],
                };
                let none = sheetcore::style::Border::default();
                match bmode.as_str() {
                    "all" => st.border = [bd; 4],
                    "none" => st.border = [none; 4],
                    "outer" => {
                        if c == c1 {
                            st.border[0] = bd;
                        }
                        if c == c2 {
                            st.border[1] = bd;
                        }
                        if r == r1 {
                            st.border[2] = bd;
                        }
                        if r == r2 {
                            st.border[3] = bd;
                        }
                    }
                    _ => {}
                }
            }
        },
    )
}
