use super::*;

/// Explicit cell-count upper bound for non-axis `style_range` tool calls (consistent with
/// `fill_formula_range` and strictly within the LAN 200k style cap). Whole-row / whole-column
/// axis ranges bypass per-cell expansion via `AxisStyles` spans.
pub(super) const AI_STYLE_RANGE_MAX_CELLS: u64 = 50_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AiBorderMode {
    All,
    Outer,
    None,
}

#[derive(Clone, Debug)]
pub(super) struct AiStyleSpec {
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub clear_fill: bool,
    pub fill_rgb: Option<[u8; 3]>,
    pub font_rgb: Option<[u8; 3]>,
    pub halign: Option<u8>,
    pub format: Option<String>,
    pub borders: Option<AiBorderMode>,
}

impl AiStyleSpec {
    pub(super) fn parse(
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
                Some("all") => Some(AiBorderMode::All),
                Some("outer") => Some(AiBorderMode::Outer),
                Some("none") => Some(AiBorderMode::None),
                _ => {
                    return Err((
                        "设置样式失败".into(),
                        json!({"ok": false, "error": "borders 无效，应为 all / outer / none"}),
                    ));
                }
            },
        };
        if borders == Some(AiBorderMode::Outer) && is_axis {
            return Err((
                "设置样式失败".into(),
                json!({"ok": false, "error": "整行或整列不支持 outer 边框，请指定具体单元格区域"}),
            ));
        }
        Ok(Self {
            bold,
            italic,
            clear_fill,
            fill_rgb,
            font_rgb,
            halign,
            format,
            borders,
        })
    }

    #[inline]
    pub(super) fn is_edge_dependent(&self) -> bool {
        self.borders == Some(AiBorderMode::Outer)
    }

    pub(super) fn apply_uniform(&self, st: &mut sheetcore::style::CellStyle) {
        self.apply_common(st);
        if let Some(bmode) = self.borders {
            let bd = sheetcore::style::Border {
                style: 1,
                color: [0, 0, 0],
            };
            let none = sheetcore::style::Border::default();
            match bmode {
                AiBorderMode::All => st.border = [bd; 4],
                AiBorderMode::None => st.border = [none; 4],
                AiBorderMode::Outer => {}
            }
        }
    }

    pub(super) fn apply_with_edges(&self, st: &mut sheetcore::style::CellStyle, edges: [bool; 4]) {
        self.apply_common(st);
        if let Some(bmode) = self.borders {
            let bd = sheetcore::style::Border {
                style: 1,
                color: [0, 0, 0],
            };
            let none = sheetcore::style::Border::default();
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
    }

    fn apply_common(&self, st: &mut sheetcore::style::CellStyle) {
        if let Some(b) = self.bold {
            st.bold = b;
        }
        if let Some(it) = self.italic {
            st.italic = it;
        }
        if self.clear_fill {
            st.fill = None;
        } else if let Some(rgb) = self.fill_rgb {
            st.fill = Some(rgb);
        }
        if let Some(rgb) = self.font_rgb {
            st.color = rgb;
        }
        if let Some(ha) = self.halign {
            st.halign = ha;
        }
        if let Some(ref fmt) = self.format {
            st.format = fmt.clone();
        }
    }
}

pub(super) fn ai_style_modifier(
    args: &JsonValue,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
) -> Result<impl Fn(&mut sheetcore::style::CellStyle, u32, u32) + use<>, (String, JsonValue)> {
    let spec = AiStyleSpec::parse(args, (r1, c1, r2, c2))?;
    Ok(
        move |st: &mut sheetcore::style::CellStyle, r: u32, c: u32| {
            spec.apply_with_edges(st, [c == c1, c == c2, r == r1, r == r2]);
        },
    )
}
