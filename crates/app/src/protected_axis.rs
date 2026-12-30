use sheetcore::Workbook;
use sheetcore::style::{CellStyle, StyleTable};
use std::collections::HashMap;

fn protection_bits(style: &CellStyle) -> usize {
    usize::from(style.locked) | (usize::from(style.hidden) << 1)
}

pub(super) const STYLE_LIMIT_MESSAGE: &str = "样式数量已达上限，协作行列格式未应用";
pub(super) const LIMIT_MESSAGE: &str =
    "受保护工作表的行列交点检查超过单次上限，未应用本次格式修改，请分批设置较少的行";
pub(super) const UNDO_LABEL: &str = "设置受保护行的交点格式";

/// Counts the actual groups a row inheritance change would have to inspect,
/// including existing explicit cells. Stop before expanding any coordinates.
pub(super) fn exceeds_budget(
    wb: &Workbook,
    sheet: usize,
    rows: impl Iterator<Item = (u32, bool, usize)>,
) -> bool {
    let sh = wb.sheet(sheet);
    if sh.col_styles.is_empty() {
        return false;
    }
    let mut column_counts = [0usize; 4];
    let mut column_text = [0usize; 4];
    for span in sh.col_styles.spans() {
        let count = span.len();
        let style = wb.styles.get(span.style_id);
        let bits = protection_bits(style);
        column_counts[bits] += count;
        column_text[bits] += (style.font.len() + style.format.len()).saturating_mul(count);
    }
    let total_column_text: usize = column_text.iter().sum();
    let mut checks = 0;
    let mut text_bytes: usize = 0;
    let mut changes = HashMap::new();
    for (row, present, row_text) in rows {
        let old = sh.row_styles.get(&row).copied().unwrap_or(0);
        let bits = protection_bits(wb.styles.get(old));
        let candidates = sh.col_styles.len() - column_counts[bits];
        if candidates == 0 || changes.get(&row).copied().unwrap_or(old != 0) == present {
            continue;
        }
        checks += candidates;
        let added_text = if present {
            row_text.saturating_mul(candidates)
        } else {
            total_column_text - column_text[bits]
        };
        text_bytes = text_bytes.saturating_add(added_text);
        if checks > sheetcore::undo::MAX_DENSE_RECT_KEYS || text_bytes > crate::net::MAX_PLAIN_LINE
        {
            return true;
        }
        changes.insert(row, present);
    }
    false
}

/// A protected edit keeps the old protection bits even when removing a row default.
pub(super) fn has_sanitized_default(
    old: &CellStyle,
    requested: Option<&CellStyle>,
    default: &CellStyle,
) -> bool {
    if protection_bits(old) != protection_bits(default) {
        return true;
    }
    requested.is_some_and(|style| {
        if protection_bits(style) == protection_bits(default) {
            return style != default;
        }
        let mut fixed = style.clone();
        fixed.locked = default.locked;
        fixed.hidden = default.hidden;
        &fixed != default
    })
}

/// Applies to one incoming axis patch. All row changes precede its column changes,
/// so the column defaults remain constant while processing these rows.
#[derive(Default)]
pub(super) struct ProtectedRowIntersections {
    columns: Option<[Vec<(u32, u16)>; 4]>,
    derived: HashMap<(u16, usize), u16>,
    changes: Vec<(u32, u32, u16)>,
}

impl ProtectedRowIntersections {
    pub(super) fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub(super) fn preserve(
        &mut self,
        wb: &mut Workbook,
        sheet: usize,
        row: u32,
        old_row_id: u16,
        new_row_id: u16,
    ) {
        // Sanitization already preserves an existing row's protection bits.
        // Only introducing or removing a row default can change inheritance.
        if (old_row_id == 0) == (new_row_id == 0) || wb.sheets[sheet].col_styles.is_empty() {
            return;
        }
        let columns = self.columns.get_or_insert_with(|| {
            let mut groups: [Vec<(u32, u16)>; 4] = Default::default();
            for (&col, &id) in wb.sheets[sheet].col_styles.iter() {
                groups[protection_bits(wb.styles.get(id))].push((col, id));
            }
            groups
        });
        let introducing_row = old_row_id == 0;
        let row_bits = protection_bits(wb.styles.get(if introducing_row {
            new_row_id
        } else {
            old_row_id
        }));
        for (col_bits, columns) in columns.iter().enumerate() {
            if col_bits == row_bits {
                continue;
            }
            for &(col, col_id) in columns {
                if wb.sheets[sheet].explicit_style_of(row, col).is_some() {
                    continue;
                }
                let (base_id, bits) = if introducing_row {
                    (new_row_id, col_bits)
                } else {
                    (col_id, row_bits)
                };
                let id = *self.derived.entry((base_id, bits)).or_insert_with(|| {
                    let mut fixed = wb.styles.get(base_id).clone();
                    fixed.locked = bits & 1 != 0;
                    fixed.hidden = bits & 2 != 0;
                    wb.styles.intern_derived(base_id, fixed)
                });
                wb.sheets[sheet].set_style(row, col, id);
                self.changes.push((row, col, id));
            }
        }
    }

    pub(super) fn into_wire_styles(
        self,
        styles: &StyleTable,
    ) -> impl Iterator<Item = (u32, u32, CellStyle)> + '_ {
        self.changes
            .into_iter()
            .map(move |(row, col, id)| (row, col, styles.get(id).clone()))
    }
}
