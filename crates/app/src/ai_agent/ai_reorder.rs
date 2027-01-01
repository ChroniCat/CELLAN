//! Sort and duplicate-removal requests from the assistant.
//!
//! Every request becomes the same [`Operation`] the ribbon commands use, so rows
//! move as whole records: filters are recalculated, notes and links travel with
//! their row, and a room receives one ordered transaction instead of loose cells.

use super::ai_objects_ops::{parse_col_letters, parse_sort_key};
use super::confirmation::{ai_sort_key, data_bounds};
use super::{checked_ai_data_range, AiPendingPreview};
use crate::data_reorder::Operation;
use serde_json::Value as JsonValue;
use sheetcore::data_tools::{self, RowPictures, SortKey, SortMode};
use sheetcore::model::{col_label, Sheet, Workbook};
use sheetcore::sort_filter;
use std::sync::Arc;

type Rect = (u32, u32, u32, u32);

/// Diff rows shown on the confirmation card.
const SAMPLE: usize = super::confirmation::DIFF_SAMPLE;

pub(super) fn is_reorder(op: &str) -> bool {
    matches!(op, "sort_asc" | "sort_desc" | "multi_sort" | "deduplicate")
}

/// A validated request. `header` is the caller's answer, or the detected one.
pub(super) enum AiReorder {
    /// One key, with the header rows worked out by the sort itself.
    Rows { col: u32, asc: bool },
    Keys { keys: Vec<SortKey>, header: bool, described: String },
    Dedup { cols: Vec<u32>, header: bool, described: Option<String> },
}

pub(super) struct ReorderPreview {
    pub preview: AiPendingPreview,
    /// Extra wording for the confirmation card.
    pub note: Option<String>,
    pub removed_rows: usize,
}

fn header_argument(args: &JsonValue) -> Result<Option<bool>, String> {
    match args.get("has_header") {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err("has_header 需为 true 或 false".into()),
    }
}

fn dedup_columns(args: &JsonValue, (_, c1, _, c2): Rect) -> Result<Vec<u32>, String> {
    let items = match args.get("columns") {
        None | Some(JsonValue::Null) => return Ok(Vec::new()),
        Some(JsonValue::Array(items)) => items,
        Some(_) => return Err("columns 需为工作表列字母数组，如 [\"A\",\"C\"]".into()),
    };
    let mut cols = Vec::with_capacity(items.len());
    for item in items {
        // A bare number could count from 0, from 1, or from the range. Ask for the letter.
        let col = item
            .as_str()
            .and_then(parse_col_letters)
            .ok_or_else(|| format!("columns 只接受工作表列字母，如 [\"A\",\"C\"]，收到 {item}"))?;
        if !(c1..=c2).contains(&col) {
            return Err(format!("去重列 {} 不在目标区域范围内", col_label(col)));
        }
        if !cols.contains(&col) {
            cols.push(col);
        }
    }
    Ok(cols)
}

impl AiReorder {
    pub(super) fn parse(sheet: &Sheet, rect: Rect, args: &JsonValue) -> Result<Self, String> {
        let (r1, c1, r2, c2) = rect;
        let header_arg = header_argument(args)?;
        match args.get("op").and_then(JsonValue::as_str).unwrap_or("") {
            op @ ("sort_asc" | "sort_desc") => {
                let (col, asc) = (ai_sort_key(args, c1, c2)?, op == "sort_asc");
                let Some(header) = header_arg else {
                    return Ok(Self::Rows { col, asc });
                };
                let key = SortKey { col, asc, ignore_case: true, mode: SortMode::Default };
                Ok(Self::Keys {
                    described: format!("{}列{}", col_label(col), if asc { "升序" } else { "降序" }),
                    keys: vec![key],
                    header,
                })
            }
            "multi_sort" => {
                let items = args
                    .get("sort_keys")
                    .and_then(JsonValue::as_array)
                    .filter(|items| !items.is_empty())
                    .ok_or("多列排序至少需要 1 个 sort_keys 项")?;
                let mut keys = Vec::with_capacity(items.len());
                let mut described = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    let (key, text) = parse_sort_key(item, i, c1, c2)?;
                    keys.push(key);
                    described.push(text);
                }
                // The same default as the sort dialog, which knows tables and filters.
                let header = header_arg
                    .unwrap_or_else(|| crate::data_dialogs_ui::default_sort_header(sheet, rect, false));
                Ok(Self::Keys { keys, header, described: described.join("、") })
            }
            "deduplicate" => {
                let cols = dedup_columns(args, rect)?;
                let described = (!cols.is_empty() || header_arg.is_some()).then(|| {
                    if cols.is_empty() {
                        "比较全部列".to_owned()
                    } else {
                        let names: Vec<_> = cols.iter().map(|&c| col_label(c)).collect();
                        format!("按 {} 列比较", names.join("/"))
                    }
                });
                let header = header_arg
                    .unwrap_or_else(|| sort_filter::has_header(sheet, r1, c1, r2, c2));
                Ok(Self::Dedup { cols, header, described })
            }
            other => Err(format!("不支持的重排操作 '{other}'")),
        }
    }

    fn note(&self) -> Option<String> {
        let (text, header) = match self {
            Self::Rows { .. } | Self::Dedup { described: None, .. } => return None,
            Self::Keys { described, header, .. } => (format!("按 {described} 排序"), *header),
            Self::Dedup { described: Some(described), header, .. } => (described.clone(), *header),
        };
        Some(format!("{text}，{}", if header { "首行为表头" } else { "首行参与处理" }))
    }

    /// Colour keys also read conditional formats, which need the workbook they refer to.
    pub(super) fn format_inputs(
        &self, wb: &Workbook, si: usize,
    ) -> (Option<Arc<sheetcore::style::StyleTable>>, Option<Arc<Workbook>>) {
        let by_colour = matches!(self, Self::Keys { keys, .. } if keys.iter().any(|k| {
            matches!(k.mode, SortMode::FillColor(_) | SortMode::FontColor(_))
        }));
        if !by_colour {
            return (None, None);
        }
        let book = (!wb.sheet(si).cf.blocks.is_empty()).then(|| {
            let mut snapshot = wb.clone_for_calc();
            if let Some(sheet) = snapshot.sheets.get_mut(si) {
                sheet.cf = wb.sheet(si).cf.clone();
            }
            Arc::new(snapshot)
        });
        (Some(Arc::new(wb.styles.clone())), book)
    }
}

/// What a preview needs, detached from the live workbook so a worker can use it.
pub(super) struct ReorderPreviewJob {
    request: AiReorder,
    sheet: Sheet,
    styles: sheetcore::style::StyleTable,
    pictures: Option<Workbook>,
    sort_styles: Option<Arc<sheetcore::style::StyleTable>>,
    sort_book: Option<Arc<Workbook>>,
    si: usize,
    rect: Rect,
    /// The rows that move. A snapshot has no table or filter to read the header from.
    moved: Rect,
    protected: bool,
}

impl ReorderPreviewJob {
    fn new(wb: &Workbook, si: usize, rect: Rect, args: &JsonValue) -> Result<Self, String> {
        let request = AiReorder::parse(wb.sheet(si), rect, args)?;
        let (sort_styles, sort_book) = request.format_inputs(wb, si);
        let sheet = wb.sheet(si);
        let moved = match request {
            AiReorder::Rows { col, asc } => {
                Operation::Rows { col, asc, detect_header: true }.moved_rect(sheet, rect)
            }
            _ => rect,
        };
        Ok(Self {
            pictures: (matches!(request, AiReorder::Dedup { .. }) && RowPictures::possible(wb, si))
                .then(|| wb.clone()),
            sheet: sheet.reorder_snapshot(),
            protected: sheet.protection.as_ref().is_some_and(|p| p.sheet),
            moved,
            styles: wb.styles.clone(),
            sort_styles,
            sort_book,
            request,
            si,
            rect,
        })
    }

    pub(super) fn run(&self) -> Result<ReorderPreview, String> {
        let Self { sheet, si, rect, .. } = self;
        let (si, rect) = (*si, *rect);
        let mut cells = Vec::new();
        let mut append = |delta: &sheetcore::undo::CellDelta| {
            let (old, new) = super::confirmation::reorder_diff(&self.styles, self.protected, delta);
            cells.push((delta.row, delta.col, old, new));
        };
        let mut removed_rows = 0;
        match &self.request {
            AiReorder::Dedup { cols, header, .. } => {
                sort_filter::validate_sort_region(sheet, rect)?;
                let pictures = self.pictures.as_ref()
                    .map(|book| RowPictures::read(book, si, rect, cols))
                    .unwrap_or_default();
                let plan = data_tools::plan_remove_duplicates_with_pictures(
                    sheet, si, rect, cols, *header, &pictures,
                );
                removed_rows = plan.count;
                plan.deltas.iter().take(SAMPLE).for_each(&mut append);
            }
            AiReorder::Rows { col, asc } => {
                if let Some(sort) = data_tools::CompactSort::plan(sheet, si, self.moved, *col, *asc, false)? {
                    sort.deltas().take(SAMPLE).for_each(|delta| append(&delta));
                } else {
                    let plan = sort_filter::plan_sort_axis(sheet, si, self.moved, *col, *asc, false)?;
                    plan.deltas.iter().take(SAMPLE).for_each(&mut append);
                }
            }
            AiReorder::Keys { keys, header, .. } => {
                let plan = data_tools::plan_large_sort_multi_with_context(
                    sheet, self.sort_styles.as_deref(), self.sort_book.as_deref(), si, rect, keys, *header, false,
                )?;
                match plan {
                    data_tools::MultiSortPlan::Compact(sort) => {
                        sort.deltas().take(SAMPLE).for_each(|delta| append(&delta));
                    }
                    data_tools::MultiSortPlan::Cells(plan) => {
                        plan.deltas.iter().take(SAMPLE).for_each(&mut append);
                    }
                }
            }
        }
        let mut note = self.request.note();
        if matches!(self.request, AiReorder::Dedup { .. }) {
            let count = format!("删除 {removed_rows} 行重复数据");
            note = Some(note.map_or(count.clone(), |text| format!("{text}，{count}")));
        }
        Ok(ReorderPreview {
            preview: AiPendingPreview { sheet_idx: si, rects: vec![rect], cells },
            note,
            removed_rows,
        })
    }
}

/// Prepare the before/after sample, and say how many cells it covers. The caller
/// decides whether it runs here or on a worker.
pub(super) fn preview_job(
    wb: &Workbook, si: usize, args: &JsonValue, room_lost: bool,
) -> Result<(ReorderPreviewJob, u64), String> {
    let op = args.get("op").and_then(JsonValue::as_str).unwrap_or("");
    if room_lost {
        return Err("协作连接已断开，请重连后再排序或删除重复行".into());
    }
    let sheet = wb.sheet(si);
    if op != "deduplicate"
        && sheet.protection.as_ref().is_some_and(|p| !p.can(sheetcore::protection::ProtOp::Sort))
    {
        return Err("受保护工作表禁止排序".into());
    }
    let rect = data_bounds(sheet, checked_ai_data_range(args).ok_or("range 格式无效")?, op);
    let area = u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1);
    Ok((ReorderPreviewJob::new(wb, si, rect, args)?, area))
}
