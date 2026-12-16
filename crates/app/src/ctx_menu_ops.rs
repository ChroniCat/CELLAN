//! Context menu data model, pure row/enablement builders, and narrow-host action dispatch.
//!
//! Extracted from `main.rs` under M2-4c to keep worksheet context menu construction,
//! keyboard focus navigation, enablement rules, and command dispatch isolated from `SheetApp`.

use std::borrow::Cow;

use eframe::egui;

use crate::app_state::CellSheetDialogsState;
use crate::ui_icons::Icon;
use crate::{SheetMoveDlg, ShiftCellsDlg, axis_has_zero_in_range};

// ============================================================================
// 1. Core Context Menu Types & Constants
// ============================================================================

/// 右键菜单能执行的动作
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CtxAct {
    Cut,
    Copy,
    Paste,
    PasteSpecial,
    PasteValues,
    PasteValuesVisible,
    PasteFormulas,
    PasteFormats,
    PasteTranspose,
    PasteAsPicture,
    InsertCells,
    InsertRows,
    InsertCols,
    InsertRowsCount(u32),
    InsertColsCount(u32),
    DeleteShiftLeft,
    DeleteShiftUp,
    DeleteRows,
    DeleteCols,
    DeleteEmptyRows,
    ClearContents,
    ClearAll,
    ClearFormats,
    ClearDataKeepFormulas,
    ClearFormulasKeepValues,
    ClearDuplicates,
    ClearErrors,
    ClearValidation,
    ClearComments,
    ClearHyperlinks,
    DeletePicturesAndTextBoxes,
    ToggleFilter,
    ClearFilter,
    ReapplyFilter,
    DisableFilter,
    SortAsc,
    SortDesc,
    SortCustom,
    FormatCells,
    Hyperlink,
    CellAuditBlame,
    MergeCells,
    UnmergeCells,
    EditComment,
    DeleteComment,
    FilterByCellValue,
    FilterByCellFillColor,
    FilterByCellFontColor,
    // 行号 / 列标
    SetRowHeight,
    SetColWidth,
    AutofitRows,
    AutofitCols,
    HideRows,
    UnhideRows,
    HideCols,
    UnhideCols,
    // 工作表标签
    InsertSheet,
    DeleteSheet,
    RenameSheet,
    CopySheet,
    MoveSheet,
    HideSheet,
    UnhideSheet,
    SheetList,
    ProtectSheet,
    TabColor(Option<[u8; 3]>),
    // 数据透视表上下文动作
    PivotRefresh,
    PivotRefreshAll,
    PivotChangeSource,
    PivotDrillDown,
    PivotSortValDesc,
    PivotSortValAsc,
    PivotSortLabelAsc,
    PivotSortLabelDesc,
    PivotMoreSortOptions,
    PivotAgg(sheetcore::pivot::Agg),
    PivotShowAs(sheetcore::pivot_multi::ShowAs),
    PivotExpandItem,
    PivotCollapseItem,
    PivotExpandEntireField,
    PivotCollapseEntireField,
    PivotExpandAll,
    PivotCollapseAll,
    PivotExpandToLevel(bool, usize),
    PivotFilterKeepOnly,
    PivotFilterHideSelected,
    PivotFilterClearField,
    PivotClearAllFilters,
    PivotShowFilterPages,
    PivotFilterOpenPopup(u8),
    PivotMoveItem(i8),
    PivotMoveField(i8),
    PivotToggleSubtotalField,
    PivotToggleSubtotalAxisField(bool, usize),
    PivotSubtotalAuto,
    PivotSubtotalNone,
    PivotSubtotalCustomAgg(sheetcore::pivot::Agg),
    PivotSubtotalPos(sheetcore::pivot_engine::SubtotalPos),
    PivotReportLayout(sheetcore::pivot_engine::ReportLayout),
    PivotToggleRepeatLabels,
    PivotToggleBlankLines,
    PivotToggleDrillButtons,
    PivotToggleFieldHeaders,
    PivotGrandTotals(bool, bool),
    PivotRemoveField,
    PivotRemoveGrandTotal,
    PivotGroupSelection,
    #[allow(dead_code)]
    PivotGroupField,
    PivotUngroup,
    PivotFieldSettings,
    PivotNumberFormat,
    PivotToggleFieldList,
    PivotInsertSlicer,
    PivotOptions,
    PivotDelete,
}

/// 行内数量输入类型（用于右键菜单「插入 [N] 行/列」）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CtxInlineCount {
    Rows,
    Cols,
}

/// 一行菜单项；`strip` 为真的行画粘贴选项图标条
pub(crate) struct CtxRow {
    pub(crate) label: Cow<'static, str>,
    pub(crate) icon: Option<Icon>,
    pub(crate) shortcut: &'static str,
    pub(crate) act: Option<CtxAct>,
    pub(crate) children: Vec<CtxRow>,
    pub(crate) strip: bool,
    /// 颜色块（标签颜色子菜单用）
    pub(crate) swatch: Option<[u8; 3]>,
    /// 行内插入数量输入框（行号/列标右键「插入」与单元格「插入 > 工作表行/列」）
    pub(crate) inline_count: Option<CtxInlineCount>,
    pub(crate) enabled: bool,
    pub(crate) checked: bool,
}

impl CtxRow {
    pub(crate) fn item(
        label: impl Into<Cow<'static, str>>,
        icon: Option<Icon>,
        shortcut: &'static str,
        act: CtxAct,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            shortcut,
            act: Some(act),
            children: Vec::new(),
            strip: false,
            swatch: None,
            inline_count: None,
            enabled: true,
            checked: false,
        }
    }

    pub(crate) fn parent(
        label: impl Into<Cow<'static, str>>,
        icon: Option<Icon>,
        children: Vec<CtxRow>,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            shortcut: "",
            act: None,
            children,
            strip: false,
            swatch: None,
            inline_count: None,
            enabled: true,
            checked: false,
        }
    }

    pub(crate) fn split(
        label: impl Into<Cow<'static, str>>,
        icon: Option<Icon>,
        shortcut: &'static str,
        act: CtxAct,
        children: Vec<CtxRow>,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            shortcut,
            act: Some(act),
            children,
            strip: false,
            swatch: None,
            inline_count: None,
            enabled: true,
            checked: false,
        }
    }

    pub(crate) fn with_inline_count(mut self, kind: CtxInlineCount) -> Self {
        self.inline_count = Some(kind);
        self
    }

    pub(crate) fn with_checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub(crate) fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub(crate) fn sep() -> Self {
        Self {
            label: Cow::Borrowed(""),
            icon: None,
            shortcut: "",
            act: None,
            children: Vec::new(),
            strip: false,
            swatch: None,
            inline_count: None,
            enabled: false,
            checked: false,
        }
    }

    pub(crate) fn paste_strip() -> Self {
        Self {
            label: Cow::Borrowed(""),
            icon: None,
            shortcut: "",
            act: None,
            children: Vec::new(),
            strip: true,
            swatch: None,
            inline_count: None,
            enabled: true,
            checked: false,
        }
    }

    pub(crate) fn is_sep(&self) -> bool {
        self.label.is_empty() && !self.strip
    }

    pub(crate) fn is_split(&self) -> bool {
        self.act.is_some() && !self.children.is_empty()
    }
}

/// 右键菜单的种类：单元格 / 行号 / 列标 / 工作表标签
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CtxKind {
    Cell,
    Rows,
    Cols,
    Tab,
}

/// 右键菜单状态
pub(crate) struct CtxMenuState {
    pub(crate) pos: egui::Pos2,
    /// 打开这一帧的帧号：同一帧的点击不算「点到外面」
    pub(crate) frame: u64,
    /// 展开的子菜单 (行号)
    pub(crate) sub: Option<usize>,
    pub(crate) kind: CtxKind,
    /// 行号/列号，或工作表下标
    pub(crate) idx: usize,
    /// 键盘焦点：顶层菜单行
    pub(crate) key: usize,
    /// 键盘焦点：子菜单行
    pub(crate) sub_key: usize,
}

/// 工作表标签的 8 个颜色 + 无颜色（Excel 的「工作表标签颜色」）
pub(crate) const TAB_COLORS: [(&str, [u8; 3]); 8] = [
    ("红色", [192, 0, 0]),
    ("橙色", [237, 125, 49]),
    ("黄色", [255, 192, 0]),
    ("绿色", [112, 173, 71]),
    ("青色", [0, 176, 176]),
    ("蓝色", [68, 114, 196]),
    ("紫色", [112, 48, 160]),
    ("灰色", [128, 128, 128]),
];

/// 菜单的像素尺寸（本机 Excel 365 实测：宽 246、行高 26、图标 16）
pub(crate) const CTX_W: f32 = 246.0;
pub(crate) const CTX_ROW_H: f32 = 26.0;
pub(crate) const CTX_STRIP_H: f32 = 50.0;

// ============================================================================
// 2. Pure Menu Row Builders & Focus Navigation Helpers
// ============================================================================

/// 「清除内容 | >」子菜单（对齐 WPS 实用完整档，单元格与行号/列标右键共用）
pub(crate) fn ctx_clear_children() -> Vec<CtxRow> {
    let p = crate::i18n::pick;
    vec![
        CtxRow::item(p("清除全部", "Clear All"), Some(Icon::Eraser), "", CtxAct::ClearAll),
        CtxRow::item(p("清除格式", "Clear Formats"), Some(Icon::ClearFmt), "", CtxAct::ClearFormats),
        CtxRow::item(p("清除内容", "Clear Contents"), Some(Icon::Eraser), "", CtxAct::ClearContents),
        CtxRow::sep(),
        CtxRow::item(p("清除数据(保留公式)", "Clear Values (Keep Formulas)"), Some(Icon::Grid), "", CtxAct::ClearDataKeepFormulas),
        CtxRow::item(p("清除公式(仅保留值)", "Clear Formulas (Keep Values)"), Some(Icon::Fx), "", CtxAct::ClearFormulasKeepValues),
        CtxRow::item(p("清除重复值…", "Remove Duplicates…"), Some(Icon::RemoveDup), "", CtxAct::ClearDuplicates),
        CtxRow::item(p("清除错误值", "Clear Error Values"), Some(Icon::ErrorCheck), "", CtxAct::ClearErrors),
        CtxRow::sep(),
        CtxRow::item(p("清除数据验证", "Clear Data Validation"), Some(Icon::Validation), "", CtxAct::ClearValidation),
        CtxRow::item(p("清除批注", "Clear Comments"), Some(Icon::Comment), "", CtxAct::ClearComments),
        CtxRow::item(p("清除超链接", "Remove Hyperlinks"), Some(Icon::Link), "", CtxAct::ClearHyperlinks),
        CtxRow::item(p("删除图片及文本框", "Delete Pictures & Text Boxes"), Some(Icon::Image), "", CtxAct::DeletePicturesAndTextBoxes),
    ]
}

/// 行号 / 列标菜单（Excel 365 / WPS 行头与列头菜单，条目一致，只是「行高/列宽」互换）
pub(crate) fn ctx_head_rows(is_col: bool) -> Vec<CtxRow> {
    let p = crate::i18n::pick;
    let size_label = if is_col { p("列宽…", "Column Width…") } else { p("行高…", "Row Height…") };
    let fit_label = if is_col { p("最适合的列宽", "AutoFit Column Width") } else { p("最适合的行高", "AutoFit Row Height") };
    let size_act = if is_col { CtxAct::SetColWidth } else { CtxAct::SetRowHeight };
    let fit_act = if is_col { CtxAct::AutofitCols } else { CtxAct::AutofitRows };
    let hide_act = if is_col { CtxAct::HideCols } else { CtxAct::HideRows };
    let unhide_act = if is_col { CtxAct::UnhideCols } else { CtxAct::UnhideRows };
    let ins = if is_col { CtxAct::InsertCols } else { CtxAct::InsertRows };
    let del = if is_col { CtxAct::DeleteCols } else { CtxAct::DeleteRows };
    vec![
        CtxRow::item(p("剪切", "Cut"), Some(Icon::Cut), "Ctrl+X", CtxAct::Cut),
        CtxRow::item(p("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
        CtxRow::item(p("粘贴", "Paste"), Some(Icon::Paste), "Ctrl+V", CtxAct::Paste),
        CtxRow::paste_strip(),
        CtxRow::sep(),
        CtxRow::item(p("选择性粘贴…", "Paste Special…"), None, "Ctrl+Alt+V", CtxAct::PasteSpecial),
        CtxRow::sep(),
        CtxRow::item(p("插入", "Insert"), Some(Icon::Plus), "", ins)
            .with_inline_count(if is_col {
                CtxInlineCount::Cols
            } else {
                CtxInlineCount::Rows
            }),
        CtxRow::item(p("删除", "Delete"), Some(Icon::DeleteCell), "", del),
        CtxRow::split(
            p("清除内容", "Clear Contents"),
            Some(Icon::Eraser),
            "Delete",
            CtxAct::ClearContents,
            ctx_clear_children(),
        ),
        CtxRow::sep(),
        CtxRow::item(size_label, None, "", size_act),
        CtxRow::item(fit_label, None, "", fit_act),
        CtxRow::item(p("隐藏", "Hide"), None, "", hide_act),
        CtxRow::item(p("取消隐藏", "Unhide"), None, "", unhide_act),
        CtxRow::sep(),
        CtxRow::item(p("设置单元格格式…", "Format Cells…"), Some(Icon::FontColor), "Ctrl+1", CtxAct::FormatCells),
    ]
}

/// 工作表标签菜单
pub(crate) fn ctx_tab_rows() -> Vec<CtxRow> {
    let p = crate::i18n::pick;
    let mut colors = vec![CtxRow::item(p("无颜色", "No Color"), None, "", CtxAct::TabColor(None))];
    for (name, rgb) in TAB_COLORS.iter() {
        let mut r = CtxRow::item(crate::i18n::tr(name), None, "", CtxAct::TabColor(Some(*rgb)));
        r.swatch = Some(*rgb);
        colors.push(r);
    }
    vec![
        CtxRow::item(p("插入…", "Insert…"), Some(Icon::Plus), "", CtxAct::InsertSheet),
        CtxRow::item(p("删除", "Delete"), Some(Icon::Eraser), "", CtxAct::DeleteSheet),
        CtxRow::item(p("重命名", "Rename"), None, "", CtxAct::RenameSheet),
        CtxRow::item(p("复制", "Duplicate"), None, "", CtxAct::CopySheet),
        CtxRow::item(p("移动或复制…", "Move or Copy…"), None, "", CtxAct::MoveSheet),
        CtxRow::item(p("隐藏工作表", "Hide Sheet"), None, "", CtxAct::HideSheet),
        CtxRow::item(p("取消隐藏…", "Unhide…"), None, "", CtxAct::UnhideSheet),
        CtxRow::sep(),
        CtxRow::item(p("工作表列表…", "All Sheets…"), None, "", CtxAct::SheetList),
        CtxRow::sep(),
        CtxRow::parent(p("工作表标签颜色", "Tab Color"), None, colors),
        CtxRow::sep(),
        CtxRow::item(p("保护工作表…", "Protect Sheet…"), Some(Icon::Lock), "", CtxAct::ProtectSheet),
    ]
}

/// 单元格右键菜单的条目（照本机 Excel 365 的单元格菜单排；仅工作簿开启编辑审计或已有审计记录时展示修改记录入口）
pub(crate) fn ctx_menu_rows(has_filter: bool, audit_active: bool) -> Vec<CtxRow> {
    let p = crate::i18n::pick;
    let mut rows = vec![
        CtxRow::item(p("剪切", "Cut"), Some(Icon::Cut), "Ctrl+X", CtxAct::Cut),
        CtxRow::item(p("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
        CtxRow::item(p("粘贴", "Paste"), Some(Icon::Paste), "Ctrl+V", CtxAct::Paste),
        CtxRow::paste_strip(),
        CtxRow::sep(),
        CtxRow::item(p("选择性粘贴…", "Paste Special…"), None, "Ctrl+Alt+V", CtxAct::PasteSpecial),
        CtxRow::sep(),
        CtxRow::parent(
            p("插入", "Insert"),
            Some(Icon::Plus),
            vec![
                CtxRow::item(p("单元格…", "Cells…"), None, "", CtxAct::InsertCells),
                CtxRow::item(p("工作表行", "Sheet Rows"), None, "", CtxAct::InsertRows)
                    .with_inline_count(CtxInlineCount::Rows),
                CtxRow::item(p("工作表列", "Sheet Columns"), None, "", CtxAct::InsertCols)
                    .with_inline_count(CtxInlineCount::Cols),
            ],
        ),
        CtxRow::parent(
            p("删除", "Delete"),
            Some(Icon::DeleteCell),
            vec![
                CtxRow::item(p("右侧单元格左移", "Shift Cells Left"), Some(Icon::DeleteCell), "", CtxAct::DeleteShiftLeft),
                CtxRow::item(p("下方单元格上移", "Shift Cells Up"), Some(Icon::DeleteCell), "", CtxAct::DeleteShiftUp),
                CtxRow::item(p("整行", "Entire Row"), Some(Icon::DeleteCell), "", CtxAct::DeleteRows),
                CtxRow::item(p("整列", "Entire Column"), Some(Icon::DeleteCell), "", CtxAct::DeleteCols),
                CtxRow::item(p("删除空行", "Delete Blank Rows"), Some(Icon::Eraser), "", CtxAct::DeleteEmptyRows),
            ],
        ),
        CtxRow::split(
            p("清除内容", "Clear Contents"),
            Some(Icon::Eraser),
            "Delete",
            CtxAct::ClearContents,
            ctx_clear_children(),
        ),
        CtxRow::sep(),
        CtxRow::parent(
            p("筛选", "Filter"),
            Some(Icon::Filter),
            if has_filter {
                vec![
                    CtxRow::item(p("按所选单元格的值筛选", "Filter by Selected Cell's Value"), None, "", CtxAct::FilterByCellValue),
                    CtxRow::item(p("按所选单元格的颜色筛选", "Filter by Selected Cell's Color"), None, "", CtxAct::FilterByCellFillColor),
                    CtxRow::item(p("按所选单元格的字体颜色筛选", "Filter by Selected Cell's Font Color"), None, "", CtxAct::FilterByCellFontColor),
                    CtxRow::item(p("清除筛选条件", "Clear Filter"), None, "", CtxAct::ClearFilter),
                    CtxRow::item(p("重新应用", "Reapply"), None, "", CtxAct::ReapplyFilter),
                    CtxRow::item(p("关闭筛选", "Turn Off Filter"), None, "", CtxAct::DisableFilter),
                ]
            } else {
                vec![
                    CtxRow::item(p("按所选单元格的值筛选", "Filter by Selected Cell's Value"), None, "", CtxAct::FilterByCellValue),
                    CtxRow::item(p("按所选单元格的颜色筛选", "Filter by Selected Cell's Color"), None, "", CtxAct::FilterByCellFillColor),
                    CtxRow::item(p("按所选单元格的字体颜色筛选", "Filter by Selected Cell's Font Color"), None, "", CtxAct::FilterByCellFontColor),
                    CtxRow::item(p("筛选", "Filter"), None, "Ctrl+Shift+L", CtxAct::ToggleFilter),
                ]
            },
        ),
        CtxRow::parent(
            p("排序", "Sort"),
            Some(Icon::SortAsc),
            vec![
                CtxRow::item(p("升序", "Sort A to Z"), None, "", CtxAct::SortAsc),
                CtxRow::item(p("降序", "Sort Z to A"), None, "", CtxAct::SortDesc),
                CtxRow::item(p("自定义排序…", "Custom Sort…"), None, "", CtxAct::SortCustom),
            ],
        ),
        CtxRow::sep(),
        CtxRow::item(p("合并单元格", "Merge Cells"), Some(Icon::Merge), "", CtxAct::MergeCells),
        CtxRow::item(p("取消合并", "Unmerge Cells"), None, "", CtxAct::UnmergeCells),
        CtxRow::item(p("插入/编辑批注", "Insert / Edit Comment"), Some(Icon::Comment), "Shift+F2", CtxAct::EditComment),
        CtxRow::item(p("删除批注", "Delete Comment"), None, "", CtxAct::DeleteComment),
        CtxRow::sep(),
        CtxRow::item(p("设置单元格格式…", "Format Cells…"), Some(Icon::FontColor), "Ctrl+1", CtxAct::FormatCells),
        CtxRow::item(p("超链接…", "Link…"), Some(Icon::Link), "Ctrl+K", CtxAct::Hyperlink),
    ];
    if audit_active {
        rows.push(CtxRow::sep());
        rows.push(CtxRow::item(
            p("查看此格修改记录…", "View Cell Edit History…"),
            Some(Icon::Lock),
            "",
            CtxAct::CellAuditBlame,
        ));
    }
    rows
}

pub(crate) fn ctx_menu_height(rows: &[CtxRow]) -> f32 {
    let mut h = 4.0_f32;
    for r in rows {
        h += if r.strip {
            CTX_STRIP_H
        } else if r.is_sep() {
            8.0
        } else {
            CTX_ROW_H
        };
    }
    h + 4.0
}

pub(crate) fn ctx_row_focusable(rows: &[CtxRow], i: usize) -> bool {
    rows.get(i)
        .map(|r| r.enabled && !r.is_sep() && !r.strip && (r.act.is_some() || !r.children.is_empty()))
        .unwrap_or(false)
}

/// 上下移动键盘焦点，跳过禁用项、分隔线和粘贴图标条，首尾循环。
pub(crate) fn next_ctx_row(rows: &[CtxRow], from: usize, dir: i32) -> Option<usize> {
    let n = rows.len();
    if n == 0 {
        return None;
    }
    let mut i = from as i32;
    for _ in 0..n {
        i = (i + dir).rem_euclid(n as i32);
        if ctx_row_focusable(rows, i as usize) {
            return Some(i as usize);
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn ctx_row_top(rows: &[CtxRow], idx: usize, start: f32) -> f32 {
    let mut y = start;
    for r in rows.iter().take(idx) {
        y += if r.strip {
            CTX_STRIP_H
        } else if r.is_sep() {
            8.0
        } else {
            CTX_ROW_H
        };
    }
    y
}

// ============================================================================
// 3. Dynamic Enablement & Menu Construction (Pure Functions)
// ============================================================================

/// 单元格右键菜单灰态计算所需的只读上下文快照。
#[derive(Clone, Copy, Debug)]
pub(crate) struct CellCtxMenuInput {
    pub(crate) has_filter: bool,
    pub(crate) filter_has_criteria: bool,
    pub(crate) blocked: bool,
    pub(crate) paste_ok: bool,
    pub(crate) merge_ok: bool,
    pub(crate) unmerge_ok: bool,
    pub(crate) del_note_ok: bool,
    pub(crate) del_dv_ok: bool,
    pub(crate) del_link_ok: bool,
    pub(crate) del_obj_ok: bool,
    pub(crate) is_native_pivot: bool,
    pub(crate) is_ext_pivot: bool,
    pub(crate) pivot_sidebar_open: bool,
    pub(crate) audit_active: bool,
}

/// 动态计算单元格右键菜单各行灰态（保留 Excel 365 固定顺序与高度，不可用项置灰禁用而非隐藏）
pub(crate) fn build_cell_ctx_menu_rows(
    input: &CellCtxMenuInput,
    native_pivot_rows: Option<Vec<CtxRow>>,
) -> Vec<CtxRow> {
    let in_pivot = input.is_native_pivot || input.is_ext_pivot;
    let apply_act = |act: CtxAct| -> bool {
        if in_pivot
            && matches!(
                act,
                CtxAct::Cut
                    | CtxAct::Paste
                    | CtxAct::PasteValues
                    | CtxAct::PasteValuesVisible
                    | CtxAct::PasteFormulas
                    | CtxAct::PasteFormats
                    | CtxAct::PasteTranspose
                    | CtxAct::PasteAsPicture
                    | CtxAct::PasteSpecial
                    | CtxAct::DeleteShiftLeft
                    | CtxAct::DeleteShiftUp
                    | CtxAct::DeleteRows
                    | CtxAct::DeleteCols
                    | CtxAct::InsertCells
                    | CtxAct::InsertRows
                    | CtxAct::InsertCols
                    | CtxAct::InsertRowsCount(_)
                    | CtxAct::InsertColsCount(_)
                    | CtxAct::DeleteEmptyRows
                    | CtxAct::ClearContents
                    | CtxAct::ClearAll
                    | CtxAct::ClearFormats
                    | CtxAct::ClearDataKeepFormulas
                    | CtxAct::ClearFormulasKeepValues
                    | CtxAct::ClearDuplicates
                    | CtxAct::ClearErrors
                    | CtxAct::ClearValidation
                    | CtxAct::ClearComments
                    | CtxAct::ClearHyperlinks
                    | CtxAct::DeletePicturesAndTextBoxes
                    | CtxAct::MergeCells
                    | CtxAct::UnmergeCells
                    | CtxAct::SortAsc
                    | CtxAct::SortDesc
                    | CtxAct::SortCustom
                    | CtxAct::ToggleFilter
                    | CtxAct::FilterByCellValue
                    | CtxAct::FilterByCellFillColor
                    | CtxAct::FilterByCellFontColor
            )
        {
            return false;
        }
        match act {
            CtxAct::Copy => true,
            CtxAct::Paste
            | CtxAct::PasteValues
            | CtxAct::PasteValuesVisible
            | CtxAct::PasteFormulas
            | CtxAct::PasteFormats
            | CtxAct::PasteTranspose
            | CtxAct::PasteAsPicture
            | CtxAct::PasteSpecial => input.paste_ok,
            CtxAct::MergeCells => input.merge_ok,
            CtxAct::UnmergeCells => input.unmerge_ok,
            CtxAct::DeleteComment | CtxAct::ClearComments => input.del_note_ok,
            CtxAct::ClearValidation => input.del_dv_ok,
            CtxAct::ClearHyperlinks => input.del_link_ok,
            CtxAct::DeletePicturesAndTextBoxes => input.del_obj_ok,
            CtxAct::ClearFilter | CtxAct::ReapplyFilter => input.filter_has_criteria && !input.blocked,
            _ => !input.blocked,
        }
    };

    let mut rows = if input.is_native_pivot {
        native_pivot_rows.unwrap_or_else(|| ctx_menu_rows(input.has_filter, input.audit_active))
    } else {
        ctx_menu_rows(input.has_filter, input.audit_active)
    };
    if !input.is_native_pivot && input.is_ext_pivot {
        let p = crate::i18n::pick;
        let mut pivot_rows = vec![
            CtxRow::item(p("刷新透视表", "Refresh PivotTable"), Some(Icon::PivotRefresh), "", CtxAct::PivotRefresh),
            CtxRow::item(p("查看明细（下钻）", "Show Details (Drill Down)"), Some(Icon::Find), p("双击", "Dbl-click"), CtxAct::PivotDrillDown),
            CtxRow::item(
                if input.pivot_sidebar_open {
                    p("隐藏字段列表", "Hide Field List")
                } else {
                    p("显示字段列表", "Show Field List")
                },
                Some(Icon::ViewPane),
                "",
                CtxAct::PivotToggleFieldList,
            ),
            CtxRow::item(p("删除透视表", "Delete PivotTable"), Some(Icon::Eraser), "", CtxAct::PivotDelete),
            CtxRow::sep(),
        ];
        pivot_rows.extend(rows);
        rows = pivot_rows;
    }
    for row in &mut rows {
        if row.is_sep() {
            continue;
        }
        if row.strip {
            row.enabled = input.paste_ok && !in_pivot;
            continue;
        }
        if !row.children.is_empty() {
            for kid in &mut row.children {
                if kid.is_sep() {
                    continue;
                }
                if let Some(a) = kid.act {
                    kid.enabled = kid.enabled && apply_act(a);
                }
            }
            let kids_ok = row.children.iter().any(|k| !k.is_sep() && k.enabled);
            let main_ok = row.act.is_some_and(apply_act);
            row.enabled = row.enabled && !input.blocked && (main_ok || kids_ok);
        } else if let Some(a) = row.act {
            row.enabled = row.enabled && apply_act(a);
        }
    }
    rows
}

/// 行号 / 列标右键菜单灰态计算所需的只读上下文快照。
#[derive(Clone, Copy, Debug)]
pub(crate) struct HeadCtxMenuInput {
    pub(crate) is_col: bool,
    pub(crate) blocked: bool,
    pub(crate) paste_ok: bool,
    pub(crate) del_note_ok: bool,
    pub(crate) del_dv_ok: bool,
    pub(crate) del_link_ok: bool,
    pub(crate) del_obj_ok: bool,
    pub(crate) can_hide: bool,
    pub(crate) can_unhide: bool,
}

/// 计算当前行/列选区是否允许执行「隐藏」与「取消隐藏」。
pub(crate) fn compute_head_hide_caps(
    sh: &sheetcore::Sheet,
    sel_rect: (u32, u32, u32, u32),
    is_col: bool,
    blocked: bool,
) -> (bool, bool) {
    let (r1, c1, r2, c2) = sel_rect;
    let can_hide = if is_col {
        !blocked
            && (c2 - c1 + 1) < 16_384
            && sh.hidden_cols.len() + (c2 - c1 + 1) as usize <= 16_383
    } else {
        !blocked
            && (r2 - r1 + 1) < 1_048_576
            && sh.hidden_rows_user.len() + (r2 - r1 + 1) as usize <= 1_048_575
    };
    let can_unhide = if is_col {
        let lo = c1.saturating_sub(1);
        let hi = c2.saturating_add(1).min(16_383);
        !blocked
            && (sh.hidden_cols.intersects_range(lo, hi)
                || axis_has_zero_in_range(&sh.cols, lo, hi))
    } else {
        let lo = r1.saturating_sub(1);
        let hi = r2.saturating_add(1).min(1_048_575);
        !blocked
            && (sh.hidden_rows_user.intersects_range(lo, hi)
                || axis_has_zero_in_range(&sh.rows, lo, hi))
    };
    (can_hide, can_unhide)
}

/// 动态计算行号/列标右键菜单各行灰态
pub(crate) fn build_head_ctx_menu_rows(input: &HeadCtxMenuInput) -> Vec<CtxRow> {
    let apply_act = |act: CtxAct| -> bool {
        match act {
            CtxAct::Copy => true,
            CtxAct::Paste | CtxAct::PasteValuesVisible | CtxAct::PasteSpecial => input.paste_ok,
            CtxAct::HideCols | CtxAct::HideRows => input.can_hide,
            CtxAct::UnhideCols | CtxAct::UnhideRows => input.can_unhide,
            CtxAct::ClearComments => input.del_note_ok,
            CtxAct::ClearValidation => input.del_dv_ok,
            CtxAct::ClearHyperlinks => input.del_link_ok,
            CtxAct::DeletePicturesAndTextBoxes => input.del_obj_ok,
            _ => !input.blocked,
        }
    };

    let mut rows = ctx_head_rows(input.is_col);
    for row in &mut rows {
        if row.is_sep() {
            continue;
        }
        if row.strip {
            row.enabled = input.paste_ok;
            continue;
        }
        if !row.children.is_empty() {
            for kid in &mut row.children {
                if kid.is_sep() {
                    continue;
                }
                if let Some(a) = kid.act {
                    kid.enabled = apply_act(a);
                }
            }
            let kids_ok = row.children.iter().any(|k| !k.is_sep() && k.enabled);
            let main_ok = row.act.is_some_and(apply_act);
            row.enabled = !input.blocked && (main_ok || kids_ok);
        } else if let Some(a) = row.act {
            row.enabled = apply_act(a);
        }
    }
    rows
}

/// 动态计算工作表标签右键菜单各行灰态
#[allow(dead_code)]
pub(crate) fn build_tab_ctx_menu_rows(wb: &sheetcore::Workbook, struct_ok: bool) -> Vec<CtxRow> {
    build_tab_ctx_menu_rows_with_visibility(wb, struct_ok, struct_ok)
}

/// 动态计算工作表标签右键菜单各行灰态（允许协作主持人独立控制工作表隐藏/取消隐藏）。
pub(crate) fn build_tab_ctx_menu_rows_with_visibility(
    wb: &sheetcore::Workbook,
    struct_ok: bool,
    vis_ok: bool,
) -> Vec<CtxRow> {
    let visible_sheets = wb.sheets.iter().filter(|s| !s.hidden).count();
    let any_hidden = wb.sheets.iter().any(|s| s.hidden);
    let mut rows = ctx_tab_rows();
    for row in &mut rows {
        if row.is_sep() {
            continue;
        }
        if let Some(a) = row.act {
            row.enabled = match a {
                CtxAct::InsertSheet
                | CtxAct::RenameSheet
                | CtxAct::CopySheet
                | CtxAct::MoveSheet => struct_ok,
                CtxAct::DeleteSheet => struct_ok && wb.sheets.len() > 1 && visible_sheets > 1,
                CtxAct::HideSheet => vis_ok && visible_sheets > 1,
                CtxAct::UnhideSheet => vis_ok && any_hidden,
                CtxAct::SheetList | CtxAct::ProtectSheet | CtxAct::TabColor(_) => true,
                _ => struct_ok,
            };
        }
    }
    rows
}

// ============================================================================
// 4. Narrow Host Action Dispatch
// ============================================================================

/// 右键菜单动作执行时的短生命周期可变状态视图（保留 `wb` 原字段名以服从 M1 棘轮检测）。
pub(crate) struct CtxMenuCtx<'a> {
    pub(crate) wb: &'a mut sheetcore::Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: (u32, u32),
    pub(crate) status: &'a mut String,
    pub(crate) cell_sheet: &'a mut CellSheetDialogsState,
    pub(crate) audit_blame_popup: &'a mut Option<(String, u32, u32)>,
    pub(crate) fmt_tab: &'a mut u8,
}

/// 右键菜单向宿主派发的无状态原子命令。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CtxHostOp {
    ClipCopy { cut: bool },
    ClipPaste,
    PasteSpecialApply,
    PasteValuesVisible,
    PasteAsPicture,
    Structural(sheetcore::structural::Structural),
    ShiftCells { insert: bool, shift_left: bool },
    DeleteRowsRange { r1: u32, r2: u32 },
    DeleteEmptyRowsInSel,
    ClearValues,
    ClearAll,
    ClearFormats,
    ClearDataKeepFormulas,
    ClearFormulasKeepValues,
    OpenDedupDialog,
    ClearErrorsInSel,
    ClearDvInSel,
    ClearCommentsInSel,
    ClearHyperlinksInSel,
    DeletePicturesAndTextBoxesInSel,
    StartFilter,
    ClearFilterCriteria,
    ReapplyFilter,
    DisableFilter,
    RequestSort { col: u32, asc: bool },
    RequestMultiSort,
    OpenFormatDialog,
    OpenHyperlinkDialog,
    ToggleMerge(bool),
    OpenNoteEditor,
    DeleteComments(&'static str),
    FilterByCellValue,
    FilterByCellFillColor,
    FilterByCellFontColor,
    AutofitSelRows,
    AutofitSelCols,
    SetRowsHiddenUndoable { r1: u32, r2: u32, hidden: bool },
    SetColsHiddenUndoable { c1: u32, c2: u32, hidden: bool },
    AddSheet,
    DeleteSheet(usize),
    DuplicateSheet(usize),
    HideCurrentSheet,
    OpenProtectSheetDialog,
    RunPivotCommand(&'static str),
    PivotQuickSort(sheetcore::pivot_engine::FieldSortMode),
    PivotOpenMoreSortDialog,
    PivotQuickSetAgg(sheetcore::pivot::Agg),
    PivotQuickSetShowAs(sheetcore::pivot_multi::ShowAs),
    PivotExpandOrCollapse { collapse: bool, entire_field: bool },
    PivotExpandToLevel { is_row: bool, depth: usize },
    PivotFilterKeepOrHide(bool),
    PivotClearActiveFieldFilter,
    PivotOpenFilterPopup(u8),
    PivotMoveSelectedItem(i8),
    PivotMoveActiveField(i8),
    PivotToggleSubtotalAtSel,
    PivotToggleSubtotalAxisField { is_row: bool, field_idx: usize },
    PivotSetSubtotalAuto(bool),
    PivotToggleSubtotalCustomAgg(sheetcore::pivot::Agg),
    PivotRemoveActiveField,
    PivotRemoveGrandTotalAtSel,
    PivotOpenFieldSettingsAtSel,
}

/// 右键菜单动作派发窄接口门面（零 `SheetApp` 依赖）。
pub(crate) trait CtxMenuHost {
    fn ctx_mut(&mut self) -> CtxMenuCtx<'_>;
    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn switch_sheet_view(&mut self, idx: usize) -> bool;
    fn exec_op(&mut self, op: CtxHostOp, ctx: &egui::Context);
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String>;
}

/// 执行右键菜单动作（所有跨宿主调用前均释放 `ctx_mut()` 短生命周期借用）。
pub(crate) fn run_ctx_menu_action(
    host: &mut impl CtxMenuHost,
    act: CtxAct,
    idx: usize,
    ctx: &egui::Context,
) {
    let (r1, c1, r2, c2) = host.sel_rect();
    let n_rows = r2 - r1 + 1;
    let n_cols = c2 - c1 + 1;
    match act {
        CtxAct::Cut => host.exec_op(CtxHostOp::ClipCopy { cut: true }, ctx),
        CtxAct::Copy => host.exec_op(CtxHostOp::ClipCopy { cut: false }, ctx),
        CtxAct::Paste => host.exec_op(CtxHostOp::ClipPaste, ctx),
        CtxAct::PasteValues => {
            {
                let c = host.ctx_mut();
                c.cell_sheet.ps_kind = 1;
                c.cell_sheet.ps_op = 0;
                c.cell_sheet.ps_skip_blanks = false;
                c.cell_sheet.ps_transpose = false;
            }
            host.exec_op(CtxHostOp::PasteSpecialApply, ctx);
        }
        CtxAct::PasteValuesVisible => host.exec_op(CtxHostOp::PasteValuesVisible, ctx),
        CtxAct::PasteFormulas => {
            {
                let c = host.ctx_mut();
                c.cell_sheet.ps_kind = 2;
                c.cell_sheet.ps_op = 0;
                c.cell_sheet.ps_skip_blanks = false;
                c.cell_sheet.ps_transpose = false;
            }
            host.exec_op(CtxHostOp::PasteSpecialApply, ctx);
        }
        CtxAct::PasteFormats => {
            {
                let c = host.ctx_mut();
                c.cell_sheet.ps_kind = 3;
                c.cell_sheet.ps_op = 0;
                c.cell_sheet.ps_skip_blanks = false;
                c.cell_sheet.ps_transpose = false;
            }
            host.exec_op(CtxHostOp::PasteSpecialApply, ctx);
        }
        CtxAct::PasteTranspose => {
            {
                let c = host.ctx_mut();
                c.cell_sheet.ps_kind = 0;
                c.cell_sheet.ps_op = 0;
                c.cell_sheet.ps_skip_blanks = false;
                c.cell_sheet.ps_transpose = true;
            }
            host.exec_op(CtxHostOp::PasteSpecialApply, ctx);
        }
        CtxAct::PasteAsPicture => host.exec_op(CtxHostOp::PasteAsPicture, ctx),
        CtxAct::PasteSpecial => {
            host.ctx_mut().cell_sheet.paste_special = true;
        }
        CtxAct::InsertCells => {
            host.ctx_mut().cell_sheet.shift_cells_dlg = Some(ShiftCellsDlg {
                insert: true,
                choice: 1,
            });
        }
        CtxAct::InsertRows => host.exec_op(
            CtxHostOp::Structural(sheetcore::structural::Structural::InsertRows {
                at: r1,
                n: n_rows,
            }),
            ctx,
        ),
        CtxAct::InsertCols => host.exec_op(
            CtxHostOp::Structural(sheetcore::structural::Structural::InsertCols {
                at: c1,
                n: n_cols,
            }),
            ctx,
        ),
        CtxAct::InsertRowsCount(n) => host.exec_op(
            CtxHostOp::Structural(sheetcore::structural::Structural::InsertRows {
                at: r1,
                n: n.clamp(1, 1_048_576),
            }),
            ctx,
        ),
        CtxAct::InsertColsCount(n) => host.exec_op(
            CtxHostOp::Structural(sheetcore::structural::Structural::InsertCols {
                at: c1,
                n: n.clamp(1, 16_384),
            }),
            ctx,
        ),
        CtxAct::DeleteShiftLeft => host.exec_op(
            CtxHostOp::ShiftCells {
                insert: false,
                shift_left: true,
            },
            ctx,
        ),
        CtxAct::DeleteShiftUp => host.exec_op(
            CtxHostOp::ShiftCells {
                insert: false,
                shift_left: false,
            },
            ctx,
        ),
        CtxAct::DeleteRows => host.exec_op(CtxHostOp::DeleteRowsRange { r1, r2 }, ctx),
        CtxAct::DeleteCols => host.exec_op(
            CtxHostOp::Structural(sheetcore::structural::Structural::DeleteCols {
                at: c1,
                n: n_cols,
            }),
            ctx,
        ),
        CtxAct::DeleteEmptyRows => host.exec_op(CtxHostOp::DeleteEmptyRowsInSel, ctx),
        CtxAct::ClearContents => host.exec_op(CtxHostOp::ClearValues, ctx),
        CtxAct::ClearAll => host.exec_op(CtxHostOp::ClearAll, ctx),
        CtxAct::ClearFormats => host.exec_op(CtxHostOp::ClearFormats, ctx),
        CtxAct::ClearDataKeepFormulas => host.exec_op(CtxHostOp::ClearDataKeepFormulas, ctx),
        CtxAct::ClearFormulasKeepValues => host.exec_op(CtxHostOp::ClearFormulasKeepValues, ctx),
        CtxAct::ClearDuplicates => host.exec_op(CtxHostOp::OpenDedupDialog, ctx),
        CtxAct::ClearErrors => host.exec_op(CtxHostOp::ClearErrorsInSel, ctx),
        CtxAct::ClearValidation => host.exec_op(CtxHostOp::ClearDvInSel, ctx),
        CtxAct::ClearComments => host.exec_op(CtxHostOp::ClearCommentsInSel, ctx),
        CtxAct::ClearHyperlinks => host.exec_op(CtxHostOp::ClearHyperlinksInSel, ctx),
        CtxAct::DeletePicturesAndTextBoxes => {
            host.exec_op(CtxHostOp::DeletePicturesAndTextBoxesInSel, ctx)
        }
        CtxAct::ToggleFilter => host.exec_op(CtxHostOp::StartFilter, ctx),
        CtxAct::ClearFilter => host.exec_op(CtxHostOp::ClearFilterCriteria, ctx),
        CtxAct::ReapplyFilter => host.exec_op(CtxHostOp::ReapplyFilter, ctx),
        CtxAct::DisableFilter => host.exec_op(CtxHostOp::DisableFilter, ctx),
        CtxAct::SortAsc => {
            let col = host.ctx_mut().sel.1;
            host.exec_op(CtxHostOp::RequestSort { col, asc: true }, ctx);
        }
        CtxAct::SortDesc => {
            let col = host.ctx_mut().sel.1;
            host.exec_op(CtxHostOp::RequestSort { col, asc: false }, ctx);
        }
        CtxAct::SortCustom => host.exec_op(CtxHostOp::RequestMultiSort, ctx),
        CtxAct::FormatCells => host.exec_op(CtxHostOp::OpenFormatDialog, ctx),
        CtxAct::Hyperlink => host.exec_op(CtxHostOp::OpenHyperlinkDialog, ctx),
        CtxAct::CellAuditBlame => {
            let c = host.ctx_mut();
            let sheet_name = c.wb.sheet(c.sheet_idx).name.clone();
            *c.audit_blame_popup = Some((sheet_name, c.sel.0, c.sel.1));
        }
        CtxAct::MergeCells => host.exec_op(CtxHostOp::ToggleMerge(true), ctx),
        CtxAct::UnmergeCells => host.exec_op(CtxHostOp::ToggleMerge(false), ctx),
        CtxAct::EditComment => host.exec_op(CtxHostOp::OpenNoteEditor, ctx),
        CtxAct::DeleteComment => host.exec_op(CtxHostOp::DeleteComments("删除批注"), ctx),
        CtxAct::FilterByCellValue => host.exec_op(CtxHostOp::FilterByCellValue, ctx),
        CtxAct::FilterByCellFillColor => host.exec_op(CtxHostOp::FilterByCellFillColor, ctx),
        CtxAct::FilterByCellFontColor => host.exec_op(CtxHostOp::FilterByCellFontColor, ctx),
        CtxAct::SetRowHeight => {
            let c = host.ctx_mut();
            let h = c.wb.sheet(c.sheet_idx).rows.size(c.sel.0);
            c.cell_sheet.size_dlg = Some((false, h));
        }
        CtxAct::SetColWidth => {
            let c = host.ctx_mut();
            let w = c.wb.sheet(c.sheet_idx).cols.size(c.sel.1);
            c.cell_sheet.size_dlg = Some((true, w));
        }
        CtxAct::AutofitRows => host.exec_op(CtxHostOp::AutofitSelRows, ctx),
        CtxAct::AutofitCols => host.exec_op(CtxHostOp::AutofitSelCols, ctx),
        CtxAct::HideRows => {
            host.exec_op(CtxHostOp::SetRowsHiddenUndoable { r1, r2, hidden: true }, ctx)
        }
        CtxAct::UnhideRows => {
            host.exec_op(CtxHostOp::SetRowsHiddenUndoable { r1, r2, hidden: false }, ctx)
        }
        CtxAct::HideCols => {
            host.exec_op(CtxHostOp::SetColsHiddenUndoable { c1, c2, hidden: true }, ctx)
        }
        CtxAct::UnhideCols => {
            host.exec_op(CtxHostOp::SetColsHiddenUndoable { c1, c2, hidden: false }, ctx)
        }
        CtxAct::InsertSheet => host.exec_op(CtxHostOp::AddSheet, ctx),
        CtxAct::DeleteSheet => host.exec_op(CtxHostOp::DeleteSheet(idx), ctx),
        CtxAct::RenameSheet => {
            let c = host.ctx_mut();
            if let Some(name) = c.wb.sheets.get(idx).map(|s| s.name.clone()) {
                c.cell_sheet.rename_sheet = Some((idx, name));
            }
        }
        CtxAct::CopySheet => host.exec_op(CtxHostOp::DuplicateSheet(idx), ctx),
        CtxAct::MoveSheet => {
            let c = host.ctx_mut();
            let len = c.wb.sheets.len();
            c.cell_sheet.sheet_move_dlg = Some(SheetMoveDlg {
                src: idx.min(len.saturating_sub(1)),
                copy: false,
                target: idx.min(len),
                target_doc: None,
            });
        }
        CtxAct::HideSheet => {
            let need_switch = {
                let c = host.ctx_mut();
                c.sheet_idx != idx && idx < c.wb.sheets.len()
            };
            if need_switch && !host.switch_sheet_view(idx) {
                return;
            }
            host.exec_op(CtxHostOp::HideCurrentSheet, ctx);
        }
        CtxAct::UnhideSheet => {
            host.ctx_mut().cell_sheet.unhide_open = true;
        }
        CtxAct::SheetList => {
            let c = host.ctx_mut();
            c.cell_sheet.sheet_list_open = true;
            c.cell_sheet.sheet_list_query.clear();
        }
        CtxAct::ProtectSheet => {
            let need_switch = {
                let c = host.ctx_mut();
                c.sheet_idx != idx && idx < c.wb.sheets.len()
            };
            if need_switch && !host.switch_sheet_view(idx) {
                return;
            }
            host.exec_op(CtxHostOp::OpenProtectSheetDialog, ctx);
        }
        CtxAct::TabColor(rgb) => {
            let before = {
                let c = host.ctx_mut();
                c.wb.sheets.get(idx).map(|sh| sh.tab_color)
            };
            if let Some(before) = before {
                let label = if rgb.is_some() {
                    "设置工作表标签颜色"
                } else {
                    "清除工作表标签颜色"
                };
                if host
                    .commit_peer_eq_meta(
                        idx,
                        label,
                        sheetcore::sync::SheetMetaKind::TabColor { before, after: rgb },
                    )
                    .is_ok()
                {
                    *host.ctx_mut().status = match rgb {
                        Some(_) => "已设置工作表标签颜色".into(),
                        None => "已清除工作表标签颜色".into(),
                    };
                }
            }
        }
        CtxAct::PivotRefresh => host.exec_op(CtxHostOp::RunPivotCommand("PivotRefresh"), ctx),
        CtxAct::PivotRefreshAll => host.exec_op(CtxHostOp::RunPivotCommand("PivotRefreshAll"), ctx),
        CtxAct::PivotChangeSource => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotChangeSource"), ctx)
        }
        CtxAct::PivotDrillDown => host.exec_op(CtxHostOp::RunPivotCommand("PivotDrillDown"), ctx),
        CtxAct::PivotSortValDesc => host.exec_op(
            CtxHostOp::PivotQuickSort(sheetcore::pivot_engine::FieldSortMode::ValueDesc(0)),
            ctx,
        ),
        CtxAct::PivotSortValAsc => host.exec_op(
            CtxHostOp::PivotQuickSort(sheetcore::pivot_engine::FieldSortMode::ValueAsc(0)),
            ctx,
        ),
        CtxAct::PivotSortLabelAsc => host.exec_op(
            CtxHostOp::PivotQuickSort(sheetcore::pivot_engine::FieldSortMode::PinyinAsc),
            ctx,
        ),
        CtxAct::PivotSortLabelDesc => host.exec_op(
            CtxHostOp::PivotQuickSort(sheetcore::pivot_engine::FieldSortMode::PinyinDesc),
            ctx,
        ),
        CtxAct::PivotMoreSortOptions => host.exec_op(CtxHostOp::PivotOpenMoreSortDialog, ctx),
        CtxAct::PivotAgg(agg) => host.exec_op(CtxHostOp::PivotQuickSetAgg(agg), ctx),
        CtxAct::PivotShowAs(sa) => host.exec_op(CtxHostOp::PivotQuickSetShowAs(sa), ctx),
        CtxAct::PivotExpandItem => host.exec_op(
            CtxHostOp::PivotExpandOrCollapse {
                collapse: false,
                entire_field: false,
            },
            ctx,
        ),
        CtxAct::PivotCollapseItem => host.exec_op(
            CtxHostOp::PivotExpandOrCollapse {
                collapse: true,
                entire_field: false,
            },
            ctx,
        ),
        CtxAct::PivotExpandEntireField => host.exec_op(
            CtxHostOp::PivotExpandOrCollapse {
                collapse: false,
                entire_field: true,
            },
            ctx,
        ),
        CtxAct::PivotCollapseEntireField => host.exec_op(
            CtxHostOp::PivotExpandOrCollapse {
                collapse: true,
                entire_field: true,
            },
            ctx,
        ),
        CtxAct::PivotExpandAll => host.exec_op(CtxHostOp::RunPivotCommand("PivotExpandAll"), ctx),
        CtxAct::PivotCollapseAll => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotCollapseAll"), ctx)
        }
        CtxAct::PivotExpandToLevel(is_row, depth) => {
            host.exec_op(CtxHostOp::PivotExpandToLevel { is_row, depth }, ctx)
        }
        CtxAct::PivotFilterKeepOnly => host.exec_op(CtxHostOp::PivotFilterKeepOrHide(true), ctx),
        CtxAct::PivotFilterHideSelected => {
            host.exec_op(CtxHostOp::PivotFilterKeepOrHide(false), ctx)
        }
        CtxAct::PivotFilterClearField => {
            host.exec_op(CtxHostOp::PivotClearActiveFieldFilter, ctx)
        }
        CtxAct::PivotClearAllFilters => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotClearFilters"), ctx)
        }
        CtxAct::PivotShowFilterPages => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotShowFilterPages"), ctx)
        }
        CtxAct::PivotFilterOpenPopup(mode) => {
            host.exec_op(CtxHostOp::PivotOpenFilterPopup(mode), ctx)
        }
        CtxAct::PivotMoveItem(dir) => host.exec_op(CtxHostOp::PivotMoveSelectedItem(dir), ctx),
        CtxAct::PivotMoveField(op) => host.exec_op(CtxHostOp::PivotMoveActiveField(op), ctx),
        CtxAct::PivotToggleSubtotalField => {
            host.exec_op(CtxHostOp::PivotToggleSubtotalAtSel, ctx)
        }
        CtxAct::PivotToggleSubtotalAxisField(is_row, field_idx) => host.exec_op(
            CtxHostOp::PivotToggleSubtotalAxisField { is_row, field_idx },
            ctx,
        ),
        CtxAct::PivotSubtotalAuto => host.exec_op(CtxHostOp::PivotSetSubtotalAuto(true), ctx),
        CtxAct::PivotSubtotalNone => host.exec_op(CtxHostOp::PivotSetSubtotalAuto(false), ctx),
        CtxAct::PivotSubtotalCustomAgg(agg) => {
            host.exec_op(CtxHostOp::PivotToggleSubtotalCustomAgg(agg), ctx)
        }
        CtxAct::PivotSubtotalPos(pos) => {
            let cmd = match pos {
                sheetcore::pivot_engine::SubtotalPos::Bottom => "PivotSubtotalsBottom",
                sheetcore::pivot_engine::SubtotalPos::Top => "PivotSubtotalsTop",
                sheetcore::pivot_engine::SubtotalPos::Off => "PivotSubtotalsOff",
            };
            host.exec_op(CtxHostOp::RunPivotCommand(cmd), ctx);
        }
        CtxAct::PivotReportLayout(layout) => {
            let cmd = match layout {
                sheetcore::pivot_engine::ReportLayout::Compact => "PivotLayoutCompact",
                sheetcore::pivot_engine::ReportLayout::Outline => "PivotLayoutOutline",
                sheetcore::pivot_engine::ReportLayout::Tabular => "PivotLayoutTabular",
            };
            host.exec_op(CtxHostOp::RunPivotCommand(cmd), ctx);
        }
        CtxAct::PivotToggleRepeatLabels => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotRepeatLabels"), ctx)
        }
        CtxAct::PivotToggleBlankLines => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotBlankLines"), ctx)
        }
        CtxAct::PivotToggleDrillButtons => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotToggleDrillButtons"), ctx)
        }
        CtxAct::PivotToggleFieldHeaders => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotToggleFieldHeaders"), ctx)
        }
        CtxAct::PivotGrandTotals(row_g, col_g) => {
            let cmd = match (row_g, col_g) {
                (true, true) => "PivotGrandBoth",
                (true, false) => "PivotGrandRow",
                (false, true) => "PivotGrandCol",
                (false, false) => "PivotGrandOff",
            };
            host.exec_op(CtxHostOp::RunPivotCommand(cmd), ctx);
        }
        CtxAct::PivotRemoveField => host.exec_op(CtxHostOp::PivotRemoveActiveField, ctx),
        CtxAct::PivotRemoveGrandTotal => {
            host.exec_op(CtxHostOp::PivotRemoveGrandTotalAtSel, ctx)
        }
        CtxAct::PivotGroupSelection => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotGroupSelection"), ctx)
        }
        CtxAct::PivotGroupField => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotGroupField"), ctx)
        }
        CtxAct::PivotUngroup => host.exec_op(CtxHostOp::RunPivotCommand("PivotUngroup"), ctx),
        CtxAct::PivotFieldSettings => {
            host.exec_op(CtxHostOp::PivotOpenFieldSettingsAtSel, ctx)
        }
        CtxAct::PivotNumberFormat => {
            host.exec_op(CtxHostOp::OpenFormatDialog, ctx);
            *host.ctx_mut().fmt_tab = 0;
        }
        CtxAct::PivotToggleFieldList => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotFieldList"), ctx)
        }
        CtxAct::PivotInsertSlicer => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotInsertSlicer"), ctx)
        }
        CtxAct::PivotOptions => {
            host.exec_op(CtxHostOp::RunPivotCommand("PivotOptionsDialog"), ctx)
        }
        CtxAct::PivotDelete => host.exec_op(CtxHostOp::RunPivotCommand("PivotDelete"), ctx),
    }
}

// ============================================================================
// 5. Standalone Zero-SheetApp Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_cell_sheet_dialogs() -> CellSheetDialogsState {
        CellSheetDialogsState {
            paste_special: false,
            ps_kind: 0,
            ps_transpose: false,
            ps_op: 0,
            ps_skip_blanks: false,
            cf_mgr: false,
            cf_quick: false,
            cf_v1: String::new(),
            cf_v2: String::new(),
            cf_rule_dlg: None,
            spark_dlg: None,
            rich_dlg: None,
            hyper_dlg: None,
            symbol_dlg: false,
            rename_sheet: None,
            sheet_move_dlg: None,
            size_dlg: None,
            zoom_dlg: None,
            unhide_open: false,
            sheet_list_open: false,
            sheet_list_query: String::new(),
            views_open: false,
            view_new: None,
            goto_dlg: None,
            fill_series_dlg: None,
            shift_cells_dlg: None,
        }
    }

    struct MockCtxHost {
        wb: sheetcore::Workbook,
        sheet_idx: usize,
        sel: (u32, u32),
        sel_end: (u32, u32),
        doc_gen: u64,
        status: String,
        cell_sheet: CellSheetDialogsState,
        audit_blame_popup: Option<(String, u32, u32)>,
        fmt_tab: u8,
        switch_result: bool,
        switched_to: Vec<usize>,
        ops: Vec<CtxHostOp>,
    }

    impl MockCtxHost {
        fn new() -> Self {
            let mut wb = sheetcore::Workbook::new_blank();
            wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
            Self {
                wb,
                sheet_idx: 0,
                sel: (1, 2),
                sel_end: (3, 4),
                doc_gen: 10,
                status: String::new(),
                cell_sheet: empty_cell_sheet_dialogs(),
                audit_blame_popup: None,
                fmt_tab: 0,
                switch_result: true,
                switched_to: Vec::new(),
                ops: Vec::new(),
            }
        }
    }

    impl CtxMenuHost for MockCtxHost {
        fn ctx_mut(&mut self) -> CtxMenuCtx<'_> {
            CtxMenuCtx {
                wb: &mut self.wb,
                sheet_idx: self.sheet_idx,
                sel: self.sel,
                status: &mut self.status,
                cell_sheet: &mut self.cell_sheet,
                audit_blame_popup: &mut self.audit_blame_popup,
                fmt_tab: &mut self.fmt_tab,
            }
        }

        fn sel_rect(&self) -> (u32, u32, u32, u32) {
            (
                self.sel.0.min(self.sel_end.0),
                self.sel.1.min(self.sel_end.1),
                self.sel.0.max(self.sel_end.0),
                self.sel.1.max(self.sel_end.1),
            )
        }

        fn switch_sheet_view(&mut self, idx: usize) -> bool {
            self.switched_to.push(idx);
            if self.switch_result {
                self.sheet_idx = idx;
            }
            self.switch_result
        }

        fn exec_op(&mut self, op: CtxHostOp, _ctx: &egui::Context) {
            self.ops.push(op);
        }

        fn commit_peer_eq_meta(
            &mut self,
            sheet: usize,
            _label: &str,
            kind: sheetcore::sync::SheetMetaKind,
        ) -> Result<bool, String> {
            self.wb
                .sheet_meta_admission(sheet, &kind)
                .map_err(|e| e.to_owned())?;
            let changed = self.wb.apply_local_sheet_meta(sheet, &kind).is_some();
            if changed {
                self.doc_gen = self.doc_gen.wrapping_add(1);
            }
            Ok(changed)
        }
    }

    fn default_cell_input() -> CellCtxMenuInput {
        CellCtxMenuInput {
            has_filter: false,
            filter_has_criteria: false,
            blocked: false,
            paste_ok: true,
            merge_ok: true,
            unmerge_ok: false,
            del_note_ok: false,
            del_dv_ok: false,
            del_link_ok: false,
            del_obj_ok: false,
            is_native_pivot: false,
            is_ext_pivot: false,
            pivot_sidebar_open: false,
            audit_active: false,
        }
    }

    fn find_row(rows: &[CtxRow], act: CtxAct) -> Option<&CtxRow> {
        for r in rows {
            if r.act == Some(act) {
                return Some(r);
            }
            if let Some(kid) = find_row(&r.children, act) {
                return Some(kid);
            }
        }
        None
    }

    #[test]
    fn menu_height_and_focus_navigation_skip_separators_strip_and_disabled() {
        let mut rows = ctx_menu_rows(false, false);
        // Disable Cut (index 0) and Paste (index 2); index 1 is Copy (enabled), index 3 is paste strip, index 4 is sep.
        rows[0].enabled = false;
        rows[2].enabled = false;
        assert!(!ctx_row_focusable(&rows, 0));
        assert!(ctx_row_focusable(&rows, 1));
        assert!(!ctx_row_focusable(&rows, 3));
        assert!(!ctx_row_focusable(&rows, 4));
        assert_eq!(next_ctx_row(&rows, 0, 1), Some(1));
        // From Copy (1), moving forward skips disabled Paste (2), strip (3), sep (4) -> PasteSpecial (5).
        assert_eq!(next_ctx_row(&rows, 1, 1), Some(5));
        assert_eq!(next_ctx_row(&rows, 5, -1), Some(1));
        assert!(ctx_menu_height(&rows) > 300.0);
        assert_eq!(ctx_row_top(&rows, 0, 10.0), 10.0);
        assert_eq!(ctx_row_top(&rows, 1, 10.0), 10.0 + CTX_ROW_H);
    }

    #[test]
    fn cell_ctx_enablement_respects_blocked_and_external_pivot_restrictions() {
        let mut input = default_cell_input();
        input.is_ext_pivot = true;
        input.pivot_sidebar_open = true;
        let rows = build_cell_ctx_menu_rows(&input, None);
        assert_eq!(rows[0].act, Some(CtxAct::PivotRefresh));
        assert_eq!(rows[2].label.as_ref(), "隐藏字段列表");
        assert!(find_row(&rows, CtxAct::Copy).unwrap().enabled);
        assert!(!find_row(&rows, CtxAct::Cut).unwrap().enabled);
        assert!(!find_row(&rows, CtxAct::Paste).unwrap().enabled);
        assert!(!find_row(&rows, CtxAct::MergeCells).unwrap().enabled);
        assert!(!rows.iter().find(|r| r.strip).unwrap().enabled);

        let mut blocked_input = default_cell_input();
        blocked_input.blocked = true;
        blocked_input.paste_ok = false;
        blocked_input.merge_ok = false;
        let blocked_rows = build_cell_ctx_menu_rows(&blocked_input, None);
        assert!(find_row(&blocked_rows, CtxAct::Copy).unwrap().enabled);
        assert!(!find_row(&blocked_rows, CtxAct::Cut).unwrap().enabled);
        assert!(!find_row(&blocked_rows, CtxAct::FormatCells).unwrap().enabled);
        assert!(
            find_row(&blocked_rows, CtxAct::CellAuditBlame).is_none(),
            "audit_active=false 时应省略 CellAuditBlame"
        );

        let mut audit_input = default_cell_input();
        audit_input.audit_active = true;
        let audit_rows = build_cell_ctx_menu_rows(&audit_input, None);
        let audit_row = find_row(&audit_rows, CtxAct::CellAuditBlame)
            .expect("audit_active=true 时应显示 CellAuditBlame");
        assert_eq!(audit_row.label.as_ref(), "查看此格修改记录…");
        assert!(audit_row.enabled);
    }

    #[test]
    fn head_and_tab_ctx_enablement_cover_hide_unhide_and_sheet_counts() {
        let mut wb = sheetcore::Workbook::new_blank();
        let tab_single = build_tab_ctx_menu_rows(&wb, true);
        assert!(!find_row(&tab_single, CtxAct::DeleteSheet).unwrap().enabled);
        assert!(!find_row(&tab_single, CtxAct::HideSheet).unwrap().enabled);
        assert!(!find_row(&tab_single, CtxAct::UnhideSheet).unwrap().enabled);
        assert!(find_row(&tab_single, CtxAct::SheetList).unwrap().enabled);

        wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        wb.sheets.push(sheetcore::Sheet::new("Hidden"));
        wb.sheets[2].hidden = true;
        let tab_multi = build_tab_ctx_menu_rows(&wb, true);
        assert!(find_row(&tab_multi, CtxAct::DeleteSheet).unwrap().enabled);
        assert!(find_row(&tab_multi, CtxAct::HideSheet).unwrap().enabled);
        assert!(find_row(&tab_multi, CtxAct::UnhideSheet).unwrap().enabled);

        wb.sheet_mut(0).hidden_rows_user.insert(2);
        let (can_hide, can_unhide) = compute_head_hide_caps(wb.sheet(0), (1, 0, 3, 0), false, false);
        assert!(can_hide);
        assert!(can_unhide);
        let head_rows = build_head_ctx_menu_rows(&HeadCtxMenuInput {
            is_col: false,
            blocked: false,
            paste_ok: false,
            del_note_ok: false,
            del_dv_ok: false,
            del_link_ok: false,
            del_obj_ok: false,
            can_hide,
            can_unhide,
        });
        assert!(find_row(&head_rows, CtxAct::HideRows).unwrap().enabled);
        assert!(find_row(&head_rows, CtxAct::UnhideRows).unwrap().enabled);
        assert!(!find_row(&head_rows, CtxAct::Paste).unwrap().enabled);
    }

    #[test]
    fn run_ctx_menu_action_updates_state_and_dispatches_narrow_host_ops() {
        let ctx = egui::Context::default();
        let mut host = MockCtxHost::new();

        run_ctx_menu_action(&mut host, CtxAct::PasteTranspose, 0, &ctx);
        assert_eq!(host.cell_sheet.ps_kind, 0);
        assert!(host.cell_sheet.ps_transpose);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::PasteSpecialApply));

        run_ctx_menu_action(&mut host, CtxAct::PasteValuesVisible, 0, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::PasteValuesVisible));

        run_ctx_menu_action(&mut host, CtxAct::InsertRows, 0, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::Structural(
                sheetcore::structural::Structural::InsertRows { at: 1, n: 3 }
            ))
        );

        run_ctx_menu_action(&mut host, CtxAct::TabColor(Some([192, 0, 0])), 1, &ctx);
        assert_eq!(host.wb.sheets[1].tab_color, Some([192, 0, 0]));
        assert!(host.wb.sheets[1].tab_color_dirty);
        assert!(host.wb.dirty);
        assert_eq!(host.doc_gen, 11);
        assert_eq!(host.status, "已设置工作表标签颜色");

        host.fmt_tab = 3;
        run_ctx_menu_action(&mut host, CtxAct::PivotNumberFormat, 0, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::OpenFormatDialog));
        assert_eq!(host.fmt_tab, 0);

        host.switch_result = false;
        let ops_before = host.ops.len();
        run_ctx_menu_action(&mut host, CtxAct::HideSheet, 1, &ctx);
        assert_eq!(host.switched_to, vec![1]);
        assert_eq!(host.ops.len(), ops_before, "aborted switch must not hide sheet");

        host.switch_result = true;
        run_ctx_menu_action(&mut host, CtxAct::ProtectSheet, 1, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::OpenProtectSheetDialog));

        // Explicit custom row/column counts clamp >= 1 and dispatch exact Structural ops
        run_ctx_menu_action(&mut host, CtxAct::InsertRowsCount(20), 0, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::Structural(
                sheetcore::structural::Structural::InsertRows { at: 1, n: 20 }
            ))
        );
        run_ctx_menu_action(&mut host, CtxAct::InsertColsCount(8), 0, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::Structural(
                sheetcore::structural::Structural::InsertCols { at: 2, n: 8 }
            ))
        );
        run_ctx_menu_action(&mut host, CtxAct::InsertRowsCount(0), 0, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::Structural(
                sheetcore::structural::Structural::InsertRows { at: 1, n: 1 }
            ))
        );

        // Header and cell menus attach inline_count metadata without altering menu labels
        let row_head = ctx_head_rows(false);
        assert_eq!(
            find_row(&row_head, CtxAct::InsertRows).and_then(|r| r.inline_count),
            Some(CtxInlineCount::Rows)
        );
        let col_head = ctx_head_rows(true);
        assert_eq!(
            find_row(&col_head, CtxAct::InsertCols).and_then(|r| r.inline_count),
            Some(CtxInlineCount::Cols)
        );
        let cell_rows = ctx_menu_rows(false, false);
        assert_eq!(
            find_row(&cell_rows, CtxAct::InsertRows).and_then(|r| r.inline_count),
            Some(CtxInlineCount::Rows)
        );
        assert_eq!(
            find_row(&cell_rows, CtxAct::InsertCols).and_then(|r| r.inline_count),
            Some(CtxInlineCount::Cols)
        );
    }
}
