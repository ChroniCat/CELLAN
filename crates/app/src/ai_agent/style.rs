use super::*;
use sheetcore::richtext::RichRun;
use sheetcore::style::{Border, CellStyle, normalize_font};
use sheetcore::style_ext::{DiagBorder, PATTERN_STYLES, SimpleFillPattern};

/// Explicit cell-count upper bound for non-axis `style_range` tool calls (consistent with
/// `fill_formula_range` and strictly within the LAN 200k style cap). Whole-row / whole-column
/// axis ranges bypass per-cell expansion via `AxisStyles` spans.
pub(crate) const AI_STYLE_RANGE_MAX_CELLS: u64 = 50_000;
pub(crate) const MAX_RICH_RUNS_PER_CELL: usize = 256;
pub(crate) const MAX_RICH_TEXT_UTF16_UNITS: usize = 32_767;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AiBorderMode {
    All,
    Outer,
    None,
}

fn normalize_style_token(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|&c| c != '_' && c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Parses any of the 14 OOXML border style names (supporting camelCase, snake_case, and
/// kebab-case) into the `sheetcore::style::Border::style` u8 code (`0..=13`).
pub(crate) fn parse_border_style_name(s: &str) -> Option<u8> {
    match normalize_style_token(s).as_str() {
        "none" => Some(0),
        "thin" => Some(1),
        "medium" => Some(2),
        "thick" => Some(3),
        "double" => Some(4),
        "dashed" => Some(5),
        "dotted" => Some(6),
        "hair" => Some(7),
        "dashdot" => Some(8),
        "dashdotdot" => Some(9),
        "mediumdashed" => Some(10),
        "mediumdashdot" => Some(11),
        "mediumdashdotdot" => Some(12),
        "slantdashdot" => Some(13),
        _ => None,
    }
}

/// Parses horizontal alignment string into `CellStyle::halign` (`0..=5`).
pub(crate) fn parse_halign_str(s: &str) -> Option<u8> {
    match normalize_style_token(s).as_str() {
        "general" => Some(0),
        "left" => Some(1),
        "center" => Some(2),
        "right" => Some(3),
        "centeracross" | "centercontinuous" => Some(4),
        "distributed" | "justify" => Some(5),
        _ => None,
    }
}

/// Parses vertical alignment string into `CellStyle::valign` (`0..=3`).
pub(crate) fn parse_valign_str(s: &str) -> Option<u8> {
    match normalize_style_token(s).as_str() {
        "general" => Some(0),
        "top" => Some(1),
        "middle" | "center" => Some(2),
        "bottom" => Some(3),
        _ => None,
    }
}

/// Parses superscript/subscript vertical alignment (`"normal"|"superscript"|"subscript"` or `0|1|2`).
pub(crate) fn parse_vert_align_value(v: &JsonValue) -> Result<Option<u8>, String> {
    match v {
        JsonValue::Null => Ok(None),
        JsonValue::String(s) => match normalize_style_token(s).as_str() {
            "normal" | "none" => Ok(Some(0)),
            "superscript" | "sup" => Ok(Some(1)),
            "subscript" | "sub" => Ok(Some(2)),
            _ => Err("vert_align 无效，应为 normal / superscript / subscript".into()),
        },
        JsonValue::Number(n) => match n.as_u64() {
            Some(0) => Ok(Some(0)),
            Some(1) => Ok(Some(1)),
            Some(2) => Ok(Some(2)),
            _ => Err("vert_align 数值无效，应为 0（常规）/ 1（上标）/ 2（下标）".into()),
        },
        _ => Err("vert_align 无效，应为 normal / superscript / subscript 或 0 / 1 / 2".into()),
    }
}

fn parse_rgb_array(arr: &[JsonValue], field: &str) -> Result<[u8; 3], String> {
    if arr.len() != 3 {
        return Err(format!("{field} RGB 数组长度必须为 3"));
    }
    let mut rgb = [0u8; 3];
    for (slot, item) in rgb.iter_mut().zip(arr) {
        let Some(n) = item.as_u64().and_then(|v| u8::try_from(v).ok()) else {
            return Err(format!("{field} RGB 分量必须为 0..=255 整数"));
        };
        *slot = n;
    }
    Ok(rgb)
}

fn parse_optional_color_value(
    val: Option<&JsonValue>,
    field: &str,
) -> Result<Option<[u8; 3]>, String> {
    match val {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("auto")
                || trimmed.eq_ignore_ascii_case("default")
            {
                return Ok(None);
            }
            parse_hex_rgb(trimmed)
                .map(Some)
                .ok_or_else(|| format!("{field} 格式无效，应为 #RRGGBB"))
        }
        Some(JsonValue::Array(arr)) => parse_rgb_array(arr, field).map(Some),
        Some(_) => Err(format!("{field} 格式无效，应为 #RRGGBB")),
    }
}

fn parse_pattern_kind_name(raw: &str) -> Option<u8> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let norm = normalize_style_token(trimmed);
    PATTERN_STYLES.iter().position(|&(ooxml, zh, en, _)| {
        normalize_style_token(ooxml) == norm
            || zh == trimmed
            || en.eq_ignore_ascii_case(trimmed)
    })
    .map(|idx| (idx + 1) as u8)
}

/// Parses a single border side specification:
/// - `null` -> `Border::default()` (`none`)
/// - `"thin"` / `"double"` / `"dash_dot"` / `"none"` -> `Border { style, color: [0,0,0] }`
/// - `{"style": "medium", "color_hex": "#1F4E78"}` -> `Border { style, color }`
pub(crate) fn parse_border_spec(v: &JsonValue) -> Result<Border, String> {
    match v {
        JsonValue::Null => Ok(Border::default()),
        JsonValue::String(s) => {
            let style = parse_border_style_name(s)
                .ok_or_else(|| format!("边框线型无效：{s}"))?;
            Ok(Border {
                style,
                color: [0, 0, 0],
            })
        }
        JsonValue::Object(obj) => {
            let style = match obj.get("style") {
                None | Some(JsonValue::Null) => 1u8,
                Some(JsonValue::String(s)) => parse_border_style_name(s)
                    .ok_or_else(|| format!("边框线型无效：{s}"))?,
                Some(_) => return Err("边框 style 需为线型名称字符串".into()),
            };
            let color_val = obj
                .get("color_hex")
                .or_else(|| obj.get("color"))
                .or_else(|| obj.get("color_rgb"));
            let color = parse_optional_color_value(color_val, "边框颜色")?.unwrap_or([0, 0, 0]);
            if style == 0 {
                Ok(Border::default())
            } else {
                Ok(Border { style, color })
            }
        }
        _ => Err("边框配置需为线型名称字符串或包含 style/color_hex 的对象".into()),
    }
}

/// Parses a fill pattern specification:
/// - `null` / `""` / `"none"` / `{"kind": "none"}` -> `Ok(None)` (clear pattern)
/// - `"darkGray"` / `"light_grid"` -> `Ok(Some(SimpleFillPattern { kind, fg: [0,0,0] }))`
/// - `{"kind": "darkGray", "fg_hex": "#808080"}` -> `Ok(Some(SimpleFillPattern { kind, fg }))`
pub(crate) fn parse_fill_pattern_spec(
    v: &JsonValue,
) -> Result<Option<SimpleFillPattern>, String> {
    match v {
        JsonValue::Null => Ok(None),
        JsonValue::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                return Ok(None);
            }
            let kind = parse_pattern_kind_name(trimmed)
                .ok_or_else(|| format!("填充图案类型无效：{trimmed}"))?;
            Ok(Some(SimpleFillPattern { kind, fg: [0, 0, 0] }))
        }
        JsonValue::Object(obj) => {
            let kind_val = obj
                .get("kind")
                .or_else(|| obj.get("pattern"))
                .or_else(|| obj.get("type"));
            let kind = match kind_val {
                None => return Err("fill_pattern 对象缺少 kind 字段".into()),
                Some(JsonValue::Null) => return Ok(None),
                Some(JsonValue::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                        return Ok(None);
                    }
                    parse_pattern_kind_name(trimmed)
                        .ok_or_else(|| format!("填充图案类型无效：{trimmed}"))?
                }
                Some(_) => return Err("fill_pattern.kind 需为图案名称字符串".into()),
            };
            let fg_val = obj
                .get("fg_hex")
                .or_else(|| obj.get("fg"))
                .or_else(|| obj.get("color_hex"))
                .or_else(|| obj.get("color"))
                .or_else(|| obj.get("fg_rgb"));
            let fg = parse_optional_color_value(fg_val, "fill_pattern.fg_hex")?.unwrap_or([0, 0, 0]);
            Ok(Some(SimpleFillPattern { kind, fg }))
        }
        _ => Err("fill_pattern 需为图案名称字符串、对象或 null".into()),
    }
}

/// Parses a diagonal border specification:
/// - `null` / `""` / `"none"` -> `Ok(None)` (clear diagonal)
/// - `"up"` / `"down"` / `"both"` -> thin black diagonal
/// - `{"up": true, "down": false, "style": "thin", "color_hex": "#000000"}` -> `DiagBorder`
pub(crate) fn parse_diagonal_spec(v: &JsonValue) -> Result<Option<DiagBorder>, String> {
    match v {
        JsonValue::Null => Ok(None),
        JsonValue::String(s) => match normalize_style_token(s).as_str() {
            "" | "none" => Ok(None),
            "up" => Ok(Some(DiagBorder {
                style: "thin".into(),
                color: [0, 0, 0],
                color_theme: None,
                up: true,
                down: false,
            })),
            "down" => Ok(Some(DiagBorder {
                style: "thin".into(),
                color: [0, 0, 0],
                color_theme: None,
                up: false,
                down: true,
            })),
            "both" | "cross" | "x" => Ok(Some(DiagBorder {
                style: "thin".into(),
                color: [0, 0, 0],
                color_theme: None,
                up: true,
                down: true,
            })),
            _ => Err(format!("diagonal 无效：{s}（应为 up / down / both / none 或对象）")),
        },
        JsonValue::Object(obj) => {
            let style_id = match obj.get("style") {
                None | Some(JsonValue::Null) => 1u8,
                Some(JsonValue::String(s)) => parse_border_style_name(s)
                    .ok_or_else(|| format!("diagonal.style 无效：{s}"))?,
                Some(_) => return Err("diagonal.style 需为边框线型字符串".into()),
            };
            if style_id == 0 {
                return Ok(None);
            }
            let parse_flag = |key: &str| -> Result<(bool, bool), String> {
                match obj.get(key) {
                    None => Ok((false, false)),
                    Some(JsonValue::Null) => Ok((true, false)),
                    Some(JsonValue::Bool(b)) => Ok((true, *b)),
                    Some(_) => Err(format!("diagonal.{key} 需为布尔值")),
                }
            };
            let (has_up, up) = parse_flag("up")?;
            let (has_down, down) = parse_flag("down")?;
            if !up && !down {
                if has_up || has_down {
                    return Ok(None);
                }
                return Err("diagonal 需至少启用 up 或 down 之一，或传 null/\"none\" 清除".into());
            }
            let color_val = obj
                .get("color_hex")
                .or_else(|| obj.get("color"))
                .or_else(|| obj.get("color_rgb"));
            let color =
                parse_optional_color_value(color_val, "diagonal.color_hex")?.unwrap_or([0, 0, 0]);
            Ok(Some(DiagBorder {
                style: Border::ooxml_name(style_id).to_owned(),
                color,
                color_theme: None,
                up,
                down,
            }))
        }
        _ => Err("diagonal 需为对象、\"up\"/\"down\"/\"both\"/\"none\" 或 null".into()),
    }
}

/// Parses and validates an array of character-level rich text runs for a single cell.
pub(crate) fn parse_rich_runs_json(v: &JsonValue) -> Result<Vec<RichRun>, String> {
    let Some(arr) = v.as_array() else {
        return Err("rich_runs 需为非空对象数组".into());
    };
    if arr.is_empty() {
        return Err("rich_runs 不能为空数组".into());
    }
    if arr.len() > MAX_RICH_RUNS_PER_CELL {
        return Err(format!(
            "单格 rich_runs 最多 {MAX_RICH_RUNS_PER_CELL} 段（当前 {} 段）",
            arr.len()
        ));
    }
    let mut runs = Vec::with_capacity(arr.len());
    let mut total_utf16 = 0usize;
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("rich_runs[{idx}] 需为对象"));
        };
        let Some(text) = obj.get("text").and_then(JsonValue::as_str) else {
            return Err(format!("rich_runs[{idx}] 缺少字符串字段 text"));
        };
        let read_bool = |key: &str| -> Result<bool, String> {
            match obj.get(key) {
                None | Some(JsonValue::Null) => Ok(false),
                Some(JsonValue::Bool(b)) => Ok(*b),
                Some(_) => Err(format!("rich_runs[{idx}].{key} 需为布尔值")),
            }
        };
        let bold = read_bool("bold")?;
        let italic = read_bool("italic")?;
        let underline = read_bool("underline")?;
        let strikethrough = read_bool("strikethrough")?;
        let vert_align = match obj.get("vert_align") {
            None => 0u8,
            Some(val) => parse_vert_align_value(val)
                .map_err(|e| format!("rich_runs[{idx}]: {e}"))?
                .unwrap_or(0),
        };
        let color_val = obj
            .get("color_hex")
            .or_else(|| obj.get("font_hex"))
            .or_else(|| obj.get("color"))
            .or_else(|| obj.get("color_rgb"));
        let color = parse_optional_color_value(color_val, &format!("rich_runs[{idx}].color_hex"))?;
        let size = match obj.get("size").or_else(|| obj.get("font_size")) {
            None | Some(JsonValue::Null) => None,
            Some(n) => {
                let Some(sz) = n.as_f64() else {
                    return Err(format!("rich_runs[{idx}].size 需为数值"));
                };
                if !sz.is_finite() || !(1.0..=409.0).contains(&sz) {
                    return Err(format!(
                        "rich_runs[{idx}].size 需在 1..=409 范围内（当前 {sz}）"
                    ));
                }
                Some(sz as f32)
            }
        };
        let font = match obj.get("font").or_else(|| obj.get("font_family")) {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                let norm = normalize_font(s);
                (!norm.is_empty()).then_some(norm)
            }
            Some(_) => return Err(format!("rich_runs[{idx}].font 需为字符串")),
        };
        if !text.is_empty() {
            total_utf16 = total_utf16.saturating_add(text.encode_utf16().count());
            if total_utf16 > MAX_RICH_TEXT_UTF16_UNITS {
                return Err(format!(
                    "rich_runs 拼接后的文本超过单元格 {MAX_RICH_TEXT_UTF16_UNITS} UTF-16 字符上限"
                ));
            }
            runs.push(RichRun {
                text: text.to_owned(),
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
    }
    if runs.is_empty() {
        return Err("rich_runs 至少需要包含一段非空文本".into());
    }
    Ok(runs)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AiStyleSpec {
    pub font: Option<String>,
    pub size: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub double_underline: Option<bool>,
    pub accounting_underline: Option<bool>,
    pub strikethrough: Option<bool>,
    pub vert_align: Option<u8>,
    pub rotation: Option<i16>,
    pub vertical_text: Option<bool>,
    pub clear_fill: bool,
    pub fill_rgb: Option<[u8; 3]>,
    pub clear_fill_pattern: bool,
    pub fill_pattern: Option<SimpleFillPattern>,
    pub clear_font_color: bool,
    pub font_rgb: Option<[u8; 3]>,
    pub halign: Option<u8>,
    pub valign: Option<u8>,
    pub wrap: Option<bool>,
    pub shrink_to_fit: Option<bool>,
    pub indent: Option<u8>,
    pub format: Option<String>,
    pub borders: Option<AiBorderMode>,
    pub border_style: Option<u8>,
    pub border_color: Option<[u8; 3]>,
    pub border_left: Option<Border>,
    pub border_right: Option<Border>,
    pub border_top: Option<Border>,
    pub border_bottom: Option<Border>,
    pub clear_diagonal: bool,
    pub diagonal: Option<DiagBorder>,
    pub locked: Option<bool>,
    pub hidden: Option<bool>,
}

fn parse_opt_bool_key(args: &JsonValue, keys: &[&str], label: &str) -> Result<Option<bool>, String> {
    for &key in keys {
        if let Some(v) = args.get(key) {
            return match v {
                JsonValue::Null => Ok(None),
                JsonValue::Bool(b) => Ok(Some(*b)),
                _ => Err(format!("{label} 需为布尔值")),
            };
        }
    }
    Ok(None)
}

fn parse_side_border(
    args: &JsonValue,
    key: &str,
    default_color: Option<[u8; 3]>,
) -> Result<Option<Border>, String> {
    match args.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => {
            let mut bd = parse_border_spec(v).map_err(|e| format!("{key} 无效：{e}"))?;
            let has_explicit_color = v.as_object().is_some_and(|obj| {
                obj.get("color_hex").is_some_and(|c| !c.is_null())
                    || obj.get("color").is_some_and(|c| !c.is_null())
                    || obj.get("color_rgb").is_some_and(|c| !c.is_null())
            });
            if !has_explicit_color
                && bd.style != 0
                && let Some(rgb) = default_color
            {
                bd.color = rgb;
            }
            Ok(Some(bd))
        }
    }
}

/// Callers fill unused fields with "". Resets are spelled out: default, auto, none or null.
/// An empty fill alone has always cleared the fill.
fn without_blanks(args: &JsonValue) -> std::borrow::Cow<'_, JsonValue> {
    let blank = |key: &str, v: &JsonValue| {
        !matches!(key, "fill_hex" | "fill_rgb" | "value" | "formula" | "text")
            && v.as_str().is_some_and(|s| s.trim().is_empty())
    };
    match args.as_object() {
        Some(map) if map.iter().any(|(k, v)| blank(k, v)) => std::borrow::Cow::Owned(
            map.iter().filter(|(k, v)| !blank(k, v)).map(|(k, v)| (k.clone(), v.clone())).collect(),
        ),
        _ => std::borrow::Cow::Borrowed(args),
    }
}

impl AiStyleSpec {
    fn parse_flat_fields(args: &JsonValue) -> Result<Self, String> {
        let args = without_blanks(args);
        let args = args.as_ref();
        let font = match args
            .get("font")
            .or_else(|| args.get("font_family"))
            .or_else(|| args.get("font_name"))
        {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
                    Some(String::new())
                } else {
                    Some(normalize_font(trimmed))
                }
            }
            Some(_) => return Err("font 需为字体名称字符串".into()),
        };

        let size = match args.get("size").or_else(|| args.get("font_size")) {
            None | Some(JsonValue::Null) => None,
            Some(v) => {
                let Some(sz) = v.as_f64() else {
                    return Err("size 需为数值".into());
                };
                if !sz.is_finite() || (sz != 0.0 && !(1.0..=409.0).contains(&sz)) {
                    return Err("size 无效，应为 1..=409 的数值（或 0 表示默认字号）".into());
                }
                Some(sz as f32)
            }
        };

        let bold = parse_opt_bool_key(args, &["bold"], "bold")?;
        let italic = parse_opt_bool_key(args, &["italic"], "italic")?;
        let underline = parse_opt_bool_key(args, &["underline"], "underline")?;
        let double_underline =
            parse_opt_bool_key(args, &["double_underline"], "double_underline")?;
        let accounting_underline =
            parse_opt_bool_key(args, &["accounting_underline"], "accounting_underline")?;
        let strikethrough = parse_opt_bool_key(args, &["strikethrough"], "strikethrough")?;
        let vert_align = match args.get("vert_align") {
            None => None,
            Some(v) => parse_vert_align_value(v)?,
        };
        let rotation = match args.get("rotation").or_else(|| args.get("text_rotation")) {
            None | Some(JsonValue::Null) => None,
            Some(v) => {
                let deg = v.as_i64().or_else(|| {
                    v.as_f64()
                        .filter(|f| f.is_finite() && f.fract() == 0.0)
                        .map(|f| f as i64)
                });
                match deg {
                    Some(d) if (-90..=90).contains(&d) => Some(d as i16),
                    _ => return Err("rotation 无效，应为 -90..=90 的整数角度".into()),
                }
            }
        };
        let vertical_text = parse_opt_bool_key(args, &["vertical_text"], "vertical_text")?;

        let (clear_fill, fill_rgb) = match args.get("fill_hex").or_else(|| args.get("fill_rgb")) {
            None => (false, None),
            Some(JsonValue::Null) => (true, None),
            Some(JsonValue::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                    (true, None)
                } else if let Some(rgb) = parse_hex_rgb(trimmed) {
                    (false, Some(rgb))
                } else {
                    return Err("fill_hex 格式无效，应为 #RRGGBB、\"none\" 或 null".into());
                }
            }
            Some(JsonValue::Array(arr)) => (false, Some(parse_rgb_array(arr, "fill_rgb")?)),
            Some(_) => return Err("fill_hex 格式无效，应为 #RRGGBB、\"none\" 或 null".into()),
        };

        let (clear_fill_pattern, fill_pattern) = match args.get("fill_pattern") {
            None => (false, None),
            Some(v) => match parse_fill_pattern_spec(v)? {
                None => (true, None),
                Some(fp) => (false, Some(fp)),
            },
        };

        let (clear_font_color, font_rgb) =
            // Reads report the font color as `color_hex`.
            match args
                .get("font_hex")
                .or_else(|| args.get("font_rgb"))
                .or_else(|| args.get("color_hex"))
            {
                None | Some(JsonValue::Null) => (false, None),
                Some(JsonValue::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty()
                        || trimmed.eq_ignore_ascii_case("auto")
                        || trimmed.eq_ignore_ascii_case("default")
                    {
                        (true, None)
                    } else if let Some(rgb) = parse_hex_rgb(trimmed) {
                        (false, Some(rgb))
                    } else {
                        return Err("font_hex 格式无效，应为 #RRGGBB 或 auto/default".into());
                    }
                }
                Some(JsonValue::Array(arr)) => (false, Some(parse_rgb_array(arr, "font_rgb")?)),
                Some(_) => return Err("font_hex 格式无效，应为 #RRGGBB 或 auto/default".into()),
            };

        let halign = match args.get("halign") {
            None | Some(JsonValue::Null) => None,
            Some(v) => match v.as_str().and_then(parse_halign_str) {
                Some(code) => Some(code),
                None => {
                    return Err(
                        "halign 无效，应为 general / left / center / right / center_across / distributed / justify"
                            .into(),
                    );
                }
            },
        };

        let valign = match args.get("valign") {
            None | Some(JsonValue::Null) => None,
            Some(v) => match v.as_str().and_then(parse_valign_str) {
                Some(code) => Some(code),
                None => return Err("valign 无效，应为 general / top / middle / center / bottom".into()),
            },
        };

        let wrap = parse_opt_bool_key(args, &["wrap", "wrap_text"], "wrap")?;
        let shrink_to_fit = parse_opt_bool_key(args, &["shrink_to_fit"], "shrink_to_fit")?;
        let indent = match args.get("indent") {
            None | Some(JsonValue::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) if n <= 15 => Some(n as u8),
                _ => return Err("indent 无效，应为 0..=15 的整数".into()),
            },
        };

        let format = match args.get("format") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                if s.trim().is_empty() {
                    // Callers fill unused fields with "". Only "General" resets.
                    None
                } else if s.trim().eq_ignore_ascii_case("general") {
                    Some(String::new())
                } else {
                    Some(s.clone())
                }
            }
            Some(_) => return Err("format 需为数字格式字符串".into()),
        };

        // Reads report borders as an object of sides.
        let sides = args.get("borders").filter(|v| v.is_object());
        if let Some(key) = sides.and_then(JsonValue::as_object).and_then(|obj| {
            obj.keys().find(|k| !matches!(k.as_str(), "left" | "right" | "top" | "bottom"))
        }) {
            return Err(format!("borders 不支持 {key}，各边请用 left / right / top / bottom"));
        }
        let borders = match args.get("borders") {
            None | Some(JsonValue::Null | JsonValue::Object(_)) => None,
            Some(v) => match v.as_str().map(normalize_style_token).as_deref() {
                Some("all") => Some(AiBorderMode::All),
                Some("outer") => Some(AiBorderMode::Outer),
                Some("none") => Some(AiBorderMode::None),
                _ => return Err("borders 无效，应为 all / outer / none 或各边对象".into()),
            },
        };

        let border_style = match args.get("border_style") {
            None | Some(JsonValue::Null) => None,
            Some(v) => match v.as_str().and_then(parse_border_style_name) {
                Some(code) => Some(code),
                None => return Err("border_style 无效，应为有效的 OOXML 边框线型名".into()),
            },
        };

        let border_color_val = args
            .get("border_color")
            .or_else(|| args.get("border_color_hex"))
            .or_else(|| args.get("border_hex"));
        let border_color = parse_optional_color_value(border_color_val, "border_color")?;

        let side = |flat: &str, key: &str| match parse_side_border(args, flat, border_color)? {
            Some(border) => Ok(Some(border)),
            None => sides.map_or(Ok(None), |sides| parse_side_border(sides, key, border_color)),
        };
        let border_left = side("border_left", "left")?;
        let border_right = side("border_right", "right")?;
        let border_top = side("border_top", "top")?;
        let border_bottom = side("border_bottom", "bottom")?;

        let (clear_diagonal, diagonal) = match args.get("diagonal") {
            None => (false, None),
            Some(v) => match parse_diagonal_spec(v)? {
                None => (true, None),
                Some(d) => (false, Some(d)),
            },
        };

        let locked = parse_opt_bool_key(args, &["locked"], "locked")?;
        let hidden = parse_opt_bool_key(args, &["hidden"], "hidden")?;

        Ok(Self {
            font,
            size,
            bold,
            italic,
            underline,
            double_underline,
            accounting_underline,
            strikethrough,
            vert_align,
            rotation,
            vertical_text,
            clear_fill,
            fill_rgb,
            clear_fill_pattern,
            fill_pattern,
            clear_font_color,
            font_rgb,
            halign,
            valign,
            wrap,
            shrink_to_fit,
            indent,
            format,
            borders,
            border_style,
            border_color,
            border_left,
            border_right,
            border_top,
            border_bottom,
            clear_diagonal,
            diagonal,
            locked,
            hidden,
        })
    }

    /// Parses all 24 `CellStyle` fields from a JSON object (supporting optional nested `"style"`
    /// object merged with flat top-level keys) without range-area checks.
    pub(crate) fn parse_fields(args: &JsonValue) -> Result<Self, String> {
        let mut spec = match args.get("style") {
            Some(nested @ JsonValue::Object(_)) => Self::parse_flat_fields(nested)?,
            Some(JsonValue::Null) | None => Self::default(),
            Some(_) => return Err("style 需为样式属性对象".into()),
        };
        let flat = Self::parse_flat_fields(args)?;
        // Merging keeps a line style or color only together with its borders.
        let line_given = [&spec, &flat]
            .iter()
            .any(|s| s.border_style.is_some_and(|code| code != 0) || s.border_color.is_some());
        spec.merge_from(flat);
        if line_given
            && spec.borders.is_none()
            && [spec.border_left, spec.border_right, spec.border_top, spec.border_bottom]
                .iter()
                .all(Option::is_none)
        {
            return Err(
                "border_style / border_color 需同时指定 borders（all / outer）或 border_left 等单边"
                    .into(),
            );
        }
        Ok(spec)
    }

    pub(crate) fn parse(
        args: &JsonValue,
        rect: (u32, u32, u32, u32),
    ) -> Result<Self, (String, JsonValue)> {
        let (r1, c1, r2, c2) = rect;
        let is_axis = crate::cell_edit_ops::is_axis_rect(rect);
        if !is_axis {
            let area = u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1));
            if area == 0 || area > AI_STYLE_RANGE_MAX_CELLS {
                return Err((
                    "设置样式失败".into(),
                    json!({
                        "ok": false,
                        "error_code": "range_too_large",
                        "error": format!(
                            "非整行/整列样式区域超过单次上限（最多 {} 格，当前 {} 格）；请拆分为多个较小区域，或改用整列/整行范围（如 \"A:C\"、\"1:10\"）",
                            AI_STYLE_RANGE_MAX_CELLS, area
                        ),
                        "max_cells": AI_STYLE_RANGE_MAX_CELLS,
                        "requested_cells": area,
                    }),
                ));
            }
        }
        let spec = Self::parse_fields(args)
            .map_err(|err| ("设置样式失败".into(), json!({"ok": false, "error": err})))?;
        if spec.borders == Some(AiBorderMode::Outer) && is_axis {
            return Err((
                "设置样式失败".into(),
                json!({"ok": false, "error": "整行或整列不支持 outer 边框，请指定具体单元格区域"}),
            ));
        }
        Ok(spec)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.font.is_none()
            && self.size.is_none()
            && self.bold.is_none()
            && self.italic.is_none()
            && self.underline.is_none()
            && self.double_underline.is_none()
            && self.accounting_underline.is_none()
            && self.strikethrough.is_none()
            && self.vert_align.is_none()
            && self.rotation.is_none()
            && self.vertical_text.is_none()
            && !self.clear_fill
            && self.fill_rgb.is_none()
            && !self.clear_fill_pattern
            && self.fill_pattern.is_none()
            && !self.clear_font_color
            && self.font_rgb.is_none()
            && self.halign.is_none()
            && self.valign.is_none()
            && self.wrap.is_none()
            && self.shrink_to_fit.is_none()
            && self.indent.is_none()
            && self.format.is_none()
            && self.borders.is_none()
            && self.border_left.is_none()
            && self.border_right.is_none()
            && self.border_top.is_none()
            && self.border_bottom.is_none()
            && !self.clear_diagonal
            && self.diagonal.is_none()
            && self.locked.is_none()
            && self.hidden.is_none()
    }

    pub(crate) fn merge_from(&mut self, next: Self) {
        if let Some(v) = next.font {
            self.font = Some(v);
        }
        if let Some(v) = next.size {
            self.size = Some(v);
        }
        if let Some(v) = next.bold {
            self.bold = Some(v);
        }
        if let Some(v) = next.italic {
            self.italic = Some(v);
        }
        // Preserve implicit underline side-effects of `self` before `next` overwrites flags.
        if (self.double_underline == Some(true) || self.accounting_underline == Some(true))
            && self.underline.is_none()
        {
            self.underline = Some(true);
        }
        if self.underline == Some(false) {
            self.double_underline = Some(false);
            self.accounting_underline = Some(false);
        }
        if let Some(u) = next.underline {
            self.underline = Some(u);
            if !u {
                self.double_underline = Some(false);
                self.accounting_underline = Some(false);
            }
        }
        if let Some(du) = next.double_underline
            && next.underline != Some(false)
        {
            self.double_underline = Some(du);
            if du && next.underline.is_none() {
                self.underline = Some(true);
            }
        }
        if let Some(au) = next.accounting_underline
            && next.underline != Some(false)
        {
            self.accounting_underline = Some(au);
            if au && next.underline.is_none() {
                self.underline = Some(true);
            }
        }
        if let Some(v) = next.strikethrough {
            self.strikethrough = Some(v);
        }
        if let Some(v) = next.vert_align {
            self.vert_align = Some(v);
        }
        // Preserve implicit orientation side-effects of `self` before `next` overwrites either field.
        if self.rotation.is_some_and(|r| r != 0) && self.vertical_text.is_none() {
            self.vertical_text = Some(false);
        }
        if self.vertical_text == Some(true) {
            self.rotation = Some(0);
        }
        if let Some(rot) = next.rotation {
            self.rotation = Some(rot);
            if rot != 0 && next.vertical_text.is_none() {
                self.vertical_text = Some(false);
            }
        }
        if let Some(vt) = next.vertical_text {
            self.vertical_text = Some(vt);
            if vt {
                self.rotation = Some(0);
            }
        }
        if next.clear_fill {
            self.clear_fill = true;
            self.fill_rgb = None;
        } else if let Some(rgb) = next.fill_rgb {
            self.clear_fill = false;
            self.fill_rgb = Some(rgb);
        }
        if next.clear_fill_pattern {
            self.clear_fill_pattern = true;
            self.fill_pattern = None;
        } else if let Some(fp) = next.fill_pattern {
            self.clear_fill_pattern = false;
            self.fill_pattern = Some(fp);
        }
        if next.clear_font_color {
            self.clear_font_color = true;
            self.font_rgb = None;
        } else if let Some(rgb) = next.font_rgb {
            self.clear_font_color = false;
            self.font_rgb = Some(rgb);
        }
        if let Some(v) = next.halign {
            self.halign = Some(v);
        }
        if let Some(v) = next.valign {
            self.valign = Some(v);
        }
        if let Some(v) = next.wrap {
            self.wrap = Some(v);
        }
        if let Some(v) = next.shrink_to_fit {
            self.shrink_to_fit = Some(v);
        }
        if let Some(v) = next.indent {
            self.indent = Some(v);
        }
        if let Some(v) = next.format {
            self.format = Some(v);
        }
        if let Some(v) = next.borders {
            self.borders = Some(v);
            self.border_style = next.border_style;
            self.border_color = next.border_color;
            self.border_left = None;
            self.border_right = None;
            self.border_top = None;
            self.border_bottom = None;
        }
        if let Some(v) = next.border_left {
            self.border_left = Some(v);
        }
        if let Some(v) = next.border_right {
            self.border_right = Some(v);
        }
        if let Some(v) = next.border_top {
            self.border_top = Some(v);
        }
        if let Some(v) = next.border_bottom {
            self.border_bottom = Some(v);
        }
        if next.clear_diagonal {
            self.clear_diagonal = true;
            self.diagonal = None;
        } else if let Some(d) = next.diagonal {
            self.clear_diagonal = false;
            self.diagonal = Some(d);
        }
        if let Some(v) = next.locked {
            self.locked = Some(v);
        }
        if let Some(v) = next.hidden {
            self.hidden = Some(v);
        }
    }

    #[inline]
    pub(crate) fn is_edge_dependent(&self) -> bool {
        self.borders == Some(AiBorderMode::Outer)
    }

    fn preset_border(&self) -> Border {
        let style = self.border_style.unwrap_or(1);
        if style == 0 {
            Border::default()
        } else {
            Border {
                style,
                color: self.border_color.unwrap_or([0, 0, 0]),
            }
        }
    }

    fn apply_side_borders(&self, st: &mut CellStyle) {
        if let Some(b) = self.border_left {
            st.border[0] = b;
        }
        if let Some(b) = self.border_right {
            st.border[1] = b;
        }
        if let Some(b) = self.border_top {
            st.border[2] = b;
        }
        if let Some(b) = self.border_bottom {
            st.border[3] = b;
        }
    }

    pub(crate) fn apply_uniform(&self, st: &mut CellStyle) {
        self.apply_common(st);
        if let Some(bmode) = self.borders {
            let bd = self.preset_border();
            let none = Border::default();
            match bmode {
                AiBorderMode::All => st.border = [bd; 4],
                AiBorderMode::None => st.border = [none; 4],
                AiBorderMode::Outer => {}
            }
        }
        self.apply_side_borders(st);
    }

    pub(crate) fn apply_with_edges(&self, st: &mut CellStyle, edges: [bool; 4]) {
        self.apply_common(st);
        if let Some(bmode) = self.borders {
            let bd = self.preset_border();
            let none = Border::default();
            match bmode {
                AiBorderMode::All => st.border = [bd; 4],
                AiBorderMode::None => st.border = [none; 4],
                AiBorderMode::Outer => {
                    for (i, at_edge) in edges.into_iter().enumerate() {
                        if at_edge {
                            st.border[i] = bd;
                        }
                    }
                }
            }
        }
        self.apply_side_borders(st);
    }

    fn apply_common(&self, st: &mut CellStyle) {
        if let Some(ref f) = self.font {
            st.font.clone_from(f);
        }
        if let Some(sz) = self.size {
            st.size = sz;
        }
        if let Some(b) = self.bold {
            st.bold = b;
        }
        if let Some(it) = self.italic {
            st.italic = it;
        }
        if let Some(u) = self.underline {
            st.underline = u;
            if !u {
                st.double_underline = false;
                st.accounting_underline = false;
            }
        }
        if let Some(du) = self.double_underline {
            st.double_underline = du;
            if du && self.underline.is_none() {
                st.underline = true;
            }
        }
        if let Some(au) = self.accounting_underline {
            st.accounting_underline = au;
            if au && self.underline.is_none() {
                st.underline = true;
            }
        }
        if !st.underline {
            st.double_underline = false;
            st.accounting_underline = false;
        }
        if let Some(strike) = self.strikethrough {
            st.strikethrough = strike;
        }
        if let Some(va) = self.vert_align {
            st.vert_align = va;
        }
        if let Some(rot) = self.rotation {
            st.rotation = rot;
            if rot != 0 && self.vertical_text.is_none() {
                st.vertical_text = false;
            }
        }
        if let Some(vt) = self.vertical_text {
            st.vertical_text = vt;
            if vt {
                st.rotation = 0;
            }
        }
        if self.clear_fill {
            st.fill = None;
        } else if let Some(rgb) = self.fill_rgb {
            st.fill = Some(rgb);
        }
        if self.clear_fill_pattern {
            st.fill_pattern = Some(SimpleFillPattern::CLEAR);
        } else if let Some(fp) = self.fill_pattern {
            st.fill_pattern = Some(fp);
        }
        if self.clear_font_color {
            st.color = [0, 0, 0];
        } else if let Some(rgb) = self.font_rgb {
            st.color = rgb;
        }
        if let Some(ha) = self.halign {
            st.halign = ha;
        }
        if let Some(va) = self.valign {
            st.valign = va;
        }
        if let Some(w) = self.wrap {
            st.wrap = w;
        }
        if let Some(s) = self.shrink_to_fit {
            st.shrink_to_fit = s;
        }
        if let Some(ind) = self.indent {
            st.indent = ind;
        }
        if let Some(ref fmt) = self.format {
            st.format.clone_from(fmt);
        }
        if self.clear_diagonal {
            st.diagonal = None;
        } else if let Some(ref d) = self.diagonal {
            st.diagonal = Some(d.clone());
        }
        if let Some(l) = self.locked {
            st.locked = l;
        }
        if let Some(h) = self.hidden {
            st.hidden = h;
        }
    }
}

pub(crate) fn ai_style_modifier(
    args: &JsonValue,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
) -> Result<impl Fn(&mut CellStyle, u32, u32) + use<>, (String, JsonValue)> {
    let spec = AiStyleSpec::parse(args, (r1, c1, r2, c2))?;
    Ok(move |st: &mut CellStyle, r: u32, c: u32| {
        spec.apply_with_edges(st, [c == c1, c == c2, r == r1, r == r2]);
    })
}
