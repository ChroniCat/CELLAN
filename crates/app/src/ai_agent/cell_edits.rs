use super::*;
use sheetcore::style::CellStyle;

pub(super) struct ParsedEdit {
    pub row: u32,
    pub col: u32,
    pub cell: Option<Cell>,
    format: Option<String>,
    fill: Option<Option<[u8; 3]>>,
    font: Option<[u8; 3]>,
    bold: Option<bool>,
}

impl ParsedEdit {
    pub fn parse(item: &JsonValue) -> Result<Self, String> {
        let (row, col) = item["cell"]
            .as_str()
            .and_then(checked_address)
            .ok_or("单元格地址无效")?;
        let formula = item["formula"]
            .as_str()
            .map(str::trim)
            .map(|s| s.strip_prefix('=').unwrap_or(s))
            .filter(|s| !s.is_empty());
        let cell = match formula {
            Some(f) => Some(Cell {
                value: Value::Empty,
                formula: Some(f.into()),
            }),
            None => item.get("value").map(|v| Cell {
                value: json_to_cell_value(v),
                formula: None,
            }),
        };
        let rgb = |v: &JsonValue, field: &str| {
            v.as_str()
                .and_then(parse_hex_rgb)
                .ok_or_else(|| format!("{field} 需为 #RRGGBB 十六进制颜色"))
        };
        let fill = match item.get("fill_hex") {
            None => None,
            Some(JsonValue::Null) => Some(None),
            Some(v) => Some(Some(rgb(v, "fill_hex")?)),
        };
        let font = item
            .get("font_hex")
            .filter(|v| !v.is_null())
            .map(|v| rgb(v, "font_hex"))
            .transpose()?;
        Ok(Self {
            row,
            col,
            cell,
            fill,
            font,
            format: item["format"].as_str().map(str::to_owned),
            bold: item["bold"].as_bool(),
        })
    }

    pub fn has_style(&self) -> bool {
        self.format.is_some() || self.fill.is_some() || self.font.is_some() || self.bold.is_some()
    }

    pub fn apply_style(&self, style: &mut CellStyle) {
        if let Some(v) = &self.format {
            style.format.clone_from(v);
        }
        if let Some(v) = self.fill {
            style.fill = v;
        }
        if let Some(v) = self.font {
            style.color = v;
        }
        if let Some(v) = self.bold {
            style.bold = v;
        }
    }
}
