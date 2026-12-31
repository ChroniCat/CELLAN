use super::*;
use sheetcore::richtext::{RichRun, runs_text};
use sheetcore::style::CellStyle;

pub(super) struct ParsedEdit {
    pub row: u32,
    pub col: u32,
    pub cell: Option<Cell>,
    pub rich_runs: Option<Vec<RichRun>>,
    pub style: AiStyleSpec,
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
        let rich_val = item
            .get("rich_runs")
            .filter(|v| !v.is_null())
            .or_else(|| item.get("runs").filter(|v| !v.is_null()));
        let (cell, rich_runs) = if let Some(rv) = rich_val {
            if formula.is_some() {
                return Err("rich_runs 不能与 formula 同时指定".into());
            }
            let runs = style::parse_rich_runs_json(rv)?;
            let concat = runs_text(&runs);
            if let Some(val) = item.get("value")
                && !val.is_null()
            {
                match val.as_str() {
                    Some(s) if s == concat => {}
                    _ => return Err("rich_runs 拼接后的文本与 value 不一致".into()),
                }
            }
            (
                Some(Cell {
                    value: Value::Text(concat.into()),
                    formula: None,
                }),
                Some(runs),
            )
        } else {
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
            (cell, None)
        };
        let style = AiStyleSpec::parse_fields(item)?;
        Ok(Self {
            row,
            col,
            cell,
            rich_runs,
            style,
        })
    }

    pub fn has_style(&self) -> bool {
        !self.style.is_empty()
    }

    pub fn apply_style(&self, style: &mut CellStyle) {
        self.style.apply_with_edges(style, [true, true, true, true]);
    }
}
