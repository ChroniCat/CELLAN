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
    InsertRowsBelow,
    InsertRowsBelowCount(u32),
    InsertColsRight,
    InsertColsRightCount(u32),
    InsertInterleavedRows,
    InsertInterleavedCols,
    InsertCopiedRows,
    InsertCopiedCols,
    DeleteShiftLeft,
    DeleteShiftUp,
    DeleteRows,
    DeleteCols,
    DeleteEmptyRows,
    DeleteEmptyCols,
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
    DiagonalHeader,
    AiQuickExplain,
    AiQuickClean,
    AiQuickSummarize,
    AiQuickAsk,
    AiTranslateCells,
    OpenHyperlink,
    Hyperlink,
    PreviewCellImage,
    FloatCellImage,
    ExtractCellImageToFloating,
    SaveCellImageAs,
    OpenBatchImageConvert,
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
    FreezeToRow,
    FreezeToCol,
    UnfreezePanes,
    GroupRows,
    UngroupRows,
    GroupCols,
    UngroupCols,
    ClearOutline,
    HeadSortAsc,
    HeadSortDesc,
    HeadCopyStat { is_col: bool, bit: u8 },
    HeadStatFormula(HeadStatTarget, HeadStatFunc),
    // 工作表标签
    InsertSheet,
    DeleteSheet,
    RenameSheet,
    CopySheet,
    MoveSheet,
    HideSheet,
    UnhideSheet,
    SelectAllSheets,
    UngroupSheets,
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

/// 行内数量输入类型（用于右键菜单「上方/下方插入 [N] 行」「左侧/右侧插入 [N] 列」）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CtxInlineCount {
    Rows,
    RowsBelow,
    Cols,
    ColsRight,
}

/// 行统计 / 列统计支持的聚合函数。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HeadStatFunc {
    Sum,
    Average,
    Count,
    Max,
    Min,
}

impl HeadStatFunc {
    pub(crate) fn excel_name(self) -> &'static str {
        match self {
            Self::Sum => "SUM",
            Self::Average => "AVERAGE",
            Self::Count => "COUNT",
            Self::Max => "MAX",
            Self::Min => "MIN",
        }
    }

    pub(crate) fn subtotal_code(self) -> u8 {
        match self {
            Self::Sum => 109,
            Self::Average => 101,
            Self::Count => 102,
            Self::Max => 104,
            Self::Min => 105,
        }
    }

    pub(crate) fn zh_label(self) -> &'static str {
        match self {
            Self::Sum => "合计",
            Self::Average => "平均值",
            Self::Count => "计数",
            Self::Max => "最大值",
            Self::Min => "最小值",
        }
    }

    pub(crate) fn en_label(self) -> &'static str {
        match self {
            Self::Sum => "Total",
            Self::Average => "Average",
            Self::Count => "Count",
            Self::Max => "Max",
            Self::Min => "Min",
        }
    }

    pub(crate) fn menu_title(self) -> &'static str {
        let p = crate::i18n::pick;
        match self {
            Self::Sum => p("求和 (SUM)", "Sum (SUM)"),
            Self::Average => p("平均值 (AVERAGE)", "Average (AVERAGE)"),
            Self::Count => p("计数 (COUNT)", "Count (COUNT)"),
            Self::Max => p("最大值 (MAX)", "Max (MAX)"),
            Self::Min => p("最小值 (MIN)", "Min (MIN)"),
        }
    }
}

/// 行统计 / 列统计生成汇总公式的目标位置。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HeadStatTarget {
    /// 在所选行下方插入一行汇总行（对各数值列按所选行汇总）。
    InsertSummaryRowBelow,
    /// 在所选行数据右侧空白列写入每行汇总公式。
    AppendRowSummaryRight,
    /// 在所选列右侧插入一列汇总列（对各数据行按所选列汇总）。
    InsertSummaryColRight,
    /// 在所选列数据下方空白行写入每列汇总公式。
    AppendColSummaryBelow,
}

/// 剪贴板中可用于「插入已复制/已剪切的行或列」的整轴快照摘要。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HeadClipInsertKind {
    CopiedRows(u32),
    CutRows(u32),
    CopiedCols(u32),
    CutCols(u32),
}

/// 行号 / 列标右键菜单使用的选中统计摘要（只读快照，复用 `selection_stats` 缓存与后台统计）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeadSelectionSummary {
    pub(crate) total_selected: u32,
    pub(crate) interval_count: usize,
    pub(crate) visible_selected: u32,
    pub(crate) hidden_selected: u32,
    pub(crate) calculating: bool,
    pub(crate) items: Vec<crate::selection_stats::StatusStatItem>,
    pub(crate) copy_all: String,
}

/// 行号 / 列标右键菜单内的多选实时统计卡片条（支持点击快捷复制）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeadStatStrip {
    pub(crate) is_col: bool,
    pub(crate) header_text: String,
    pub(crate) calculating: bool,
    /// 可单击复制的统计芯片 `(标签, 展示值, 复制原值, 动作)`。
    pub(crate) chips: Vec<(String, String, String, CtxAct)>,
}

/// 一行菜单项；`strip` 为真的行画粘贴选项图标条；`stat_strip` 为 `Some` 的行画多选行列统计卡片条。
pub(crate) struct CtxRow {
    pub(crate) label: Cow<'static, str>,
    pub(crate) icon: Option<Icon>,
    pub(crate) shortcut: &'static str,
    pub(crate) act: Option<CtxAct>,
    pub(crate) children: Vec<CtxRow>,
    pub(crate) strip: bool,
    /// 行号/列标多选时的快捷统计摘要条
    pub(crate) stat_strip: Option<HeadStatStrip>,
    /// 颜色块（标签颜色子菜单用）
    pub(crate) swatch: Option<[u8; 3]>,
    /// 行内插入数量输入框（行号/列标右键「上方/下方插入」与单元格「插入 > 工作表行/列」）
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
            stat_strip: None,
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
            stat_strip: None,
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
            stat_strip: None,
            swatch: None,
            inline_count: None,
            enabled: true,
            checked: false,
        }
    }

    pub(crate) fn stat_strip(strip: HeadStatStrip) -> Self {
        Self {
            label: Cow::Borrowed(""),
            icon: None,
            shortcut: "",
            act: None,
            children: Vec::new(),
            strip: false,
            stat_strip: Some(strip),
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
            stat_strip: None,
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
            stat_strip: None,
            swatch: None,
            inline_count: None,
            enabled: true,
            checked: false,
        }
    }

    pub(crate) fn is_sep(&self) -> bool {
        self.label.is_empty() && !self.strip && self.stat_strip.is_none()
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
pub(crate) const CTX_STAT_STRIP_H: f32 = 48.0;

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

/// 行号 / 列标默认菜单快照（对齐 WPS 表格增强版：上方/下方插行、左侧/右侧插列、行统计/列统计、冻结、组合、列标排序筛选）
pub(crate) fn ctx_head_rows(is_col: bool) -> Vec<CtxRow> {
    build_head_ctx_menu_rows(&HeadCtxMenuInput::default_for(is_col))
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
        CtxRow::item(p("选定全部工作表", "Select All Sheets"), None, "", CtxAct::SelectAllSheets),
        CtxRow::item(p("取消组合工作表", "Ungroup Sheets"), None, "", CtxAct::UngroupSheets),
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
        CtxRow::item(p("斜线表头…", "Diagonal Header…"), Some(Icon::Border), "", CtxAct::DiagonalHeader),
        CtxRow::item(p("超链接…", "Link…"), Some(Icon::Link), "Ctrl+K", CtxAct::Hyperlink),
        CtxRow::sep(),
        CtxRow::parent(
            p("AI 助手", "AI Assistant"),
            Some(Icon::Fx),
            vec![
                CtxRow::item(
                    p("解释/诊断当前公式", "Explain / Diagnose Formula"),
                    Some(Icon::Fx),
                    "",
                    CtxAct::AiQuickExplain,
                ),
                CtxRow::item(
                    p("AI 清洗所选数据", "AI Clean Selection"),
                    Some(Icon::Eraser),
                    "",
                    CtxAct::AiQuickClean,
                ),
                CtxRow::item(
                    p("AI 洞察与摘要", "AI Summarize Selection"),
                    Some(Icon::Chart),
                    "",
                    CtxAct::AiQuickSummarize,
                ),
                CtxRow::item(
                    p("问 AI 关于所选区域…", "Ask AI About Selection…"),
                    Some(Icon::Comment),
                    "",
                    CtxAct::AiQuickAsk,
                ),
                CtxRow::sep(),
                CtxRow::item(
                    p("AI 翻译所选区域…", "AI Translate Selection…"),
                    Some(Icon::Compare),
                    "",
                    CtxAct::AiTranslateCells,
                ),
            ],
        ),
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
        } else if r.stat_strip.is_some() {
            CTX_STAT_STRIP_H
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
        .map(|r| {
            r.enabled
                && !r.is_sep()
                && !r.strip
                && r.stat_strip.is_none()
                && (r.act.is_some() || !r.children.is_empty())
        })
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
        } else if r.stat_strip.is_some() {
            CTX_STAT_STRIP_H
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

/// 活动单元格图片状态（用于单元格右键菜单按需展示「查看大图 / 转为浮动图片 / 另存为」）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum CellImageCtxKind {
    #[default]
    None,
    /// 直接本地 `DISPIMG` 内嵌图且字节在内存就绪（支持原地转为浮动图片并清除原格）。
    LocalDirect,
    /// 嵌套公式引用图或已下载就绪的远程 `IMAGE(...)`（支持提取为浮动图片并保留原格）。
    FormulaOrRemoteReady,
    /// 远程 `IMAGE(...)` 尚未允许/加载中/失败，或远端协作 `DISPIMG` 尚未同步完成。
    RemoteOrPending,
}

/// 单元格右键菜单灰态计算所需的只读上下文快照。
#[derive(Clone, Copy, Debug)]
pub(crate) struct CellCtxMenuInput {
    pub(crate) has_filter: bool,
    pub(crate) filter_has_criteria: bool,
    pub(crate) blocked: bool,
    pub(crate) can_filter: bool,
    pub(crate) can_sort: bool,
    pub(crate) paste_ok: bool,
    pub(crate) merge_ok: bool,
    pub(crate) unmerge_ok: bool,
    pub(crate) del_note_ok: bool,
    pub(crate) del_dv_ok: bool,
    pub(crate) open_link_ok: bool,
    pub(crate) del_link_ok: bool,
    pub(crate) del_obj_ok: bool,
    pub(crate) is_native_pivot: bool,
    pub(crate) is_ext_pivot: bool,
    pub(crate) pivot_sidebar_open: bool,
    pub(crate) audit_active: bool,
    pub(crate) has_formula: bool,
    pub(crate) formula_is_error: bool,
    pub(crate) cell_image_kind: CellImageCtxKind,
    pub(crate) can_edit_objects: bool,
    pub(crate) in_collab: bool,
    /// Whether a cell can give up its picture: not while the room has an older client.
    pub(crate) can_float_cells: bool,
    pub(crate) room_lost: bool,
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
            CtxAct::Copy
            | CtxAct::PreviewCellImage
            | CtxAct::OpenBatchImageConvert
            | CtxAct::AiQuickExplain
            | CtxAct::AiQuickClean
            | CtxAct::AiQuickSummarize
            | CtxAct::AiQuickAsk => true,
            CtxAct::SaveCellImageAs => matches!(
                input.cell_image_kind,
                CellImageCtxKind::LocalDirect | CellImageCtxKind::FormulaOrRemoteReady
            ),
            CtxAct::FloatCellImage => {
                !input.blocked
                    && input.can_edit_objects
                    && input.can_float_cells
                    && !input.room_lost
                    && input.cell_image_kind == CellImageCtxKind::LocalDirect
            }
            CtxAct::ExtractCellImageToFloating => {
                input.can_edit_objects
                    && !input.room_lost
                    && matches!(
                        input.cell_image_kind,
                        CellImageCtxKind::LocalDirect | CellImageCtxKind::FormulaOrRemoteReady
                    )
            }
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
            CtxAct::OpenHyperlink => input.open_link_ok,
            CtxAct::ClearHyperlinks => input.del_link_ok,
            CtxAct::DeletePicturesAndTextBoxes => input.del_obj_ok,
            CtxAct::SortAsc | CtxAct::SortDesc | CtxAct::SortCustom => input.can_sort,
            CtxAct::ToggleFilter
            | CtxAct::DisableFilter
            | CtxAct::FilterByCellValue
            | CtxAct::FilterByCellFillColor
            | CtxAct::FilterByCellFontColor => input.can_filter,
            CtxAct::ClearFilter | CtxAct::ReapplyFilter => {
                input.filter_has_criteria && input.can_filter
            }
            _ => !input.blocked,
        }
    };

    let mut rows = if input.is_native_pivot {
        native_pivot_rows.unwrap_or_else(|| ctx_menu_rows(input.has_filter, input.audit_active))
    } else {
        ctx_menu_rows(input.has_filter, input.audit_active)
    };
    for r in &mut rows {
        for ch in &mut r.children {
            if ch.act == Some(CtxAct::AiQuickExplain) {
                let lbl = if input.formula_is_error {
                    crate::i18n::pick("诊断并修复公式错误", "Diagnose & Fix Formula Error")
                } else if input.has_formula {
                    crate::i18n::pick("解释当前公式", "Explain This Formula")
                } else {
                    crate::i18n::pick("解释当前单元格", "Explain This Cell")
                };
                ch.label = Cow::Borrowed(lbl);
            }
        }
    }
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
    if !in_pivot && input.cell_image_kind != CellImageCtxKind::None {
        let p = crate::i18n::pick;
        let mut img_rows = vec![CtxRow::item(
            p("查看大图", "View Full Image"),
            Some(Icon::ZoomIn),
            p("双击", "Dbl-click"),
            CtxAct::PreviewCellImage,
        )];
        let direct = input.cell_image_kind == CellImageCtxKind::LocalDirect;
        if direct && input.can_float_cells {
            img_rows.push(CtxRow::item(
                p("转为浮动图片", "Float Over Cells"),
                Some(Icon::Image),
                "",
                CtxAct::FloatCellImage,
            ));
        }
        if direct || input.cell_image_kind == CellImageCtxKind::FormulaOrRemoteReady {
            // In a room it stays within reach: a guest cannot see whether other guests are too old
            // for the entry above.
            if !direct || input.in_collab {
                img_rows.push(CtxRow::item(
                    p("提取为浮动图片（保留原格）", "Extract as Floating Picture"),
                    Some(Icon::Image),
                    "",
                    CtxAct::ExtractCellImageToFloating,
                ));
            }
            img_rows.push(CtxRow::item(
                p("另存为图片…", "Save Image As…"),
                Some(Icon::SaveAs),
                "",
                CtxAct::SaveCellImageAs,
            ));
        }
        img_rows.push(CtxRow::item(
            p("图片批处理…", "Batch Image Tools…"),
            Some(Icon::Image),
            "",
            CtxAct::OpenBatchImageConvert,
        ));
        img_rows.push(CtxRow::sep());
        img_rows.extend(rows);
        rows = img_rows;
    }
    if input.open_link_ok
        && let Some(pos) = rows.iter().position(|r| r.act == Some(CtxAct::Hyperlink))
    {
        let p = crate::i18n::pick;
        rows.insert(
            pos,
            CtxRow::item(p("打开超链接", "Open Hyperlink"), Some(Icon::Link), "", CtxAct::OpenHyperlink),
        );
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
            // A locked cell can still expose independently permitted sort/filter commands.
            let independent = row.act.is_none() && row.children.iter().any(|k| {
                k.enabled && matches!(k.act, Some(CtxAct::FilterByCellValue | CtxAct::SortAsc))
            });
            row.enabled = row.enabled && ((!input.blocked && (main_ok || kids_ok)) || independent);
        } else if let Some(a) = row.act {
            row.enabled = row.enabled && apply_act(a);
        }
    }
    rows
}

/// 提取选区在行轴或列轴上的去重、有序、相邻合并后的闭区间列表。
pub(crate) fn selected_axis_intervals(
    rects: &[(u32, u32, u32, u32)],
    is_col: bool,
) -> Vec<(u32, u32)> {
    let mut intervals: Vec<(u32, u32)> = rects
        .iter()
        .map(|&(r1, c1, r2, c2)| {
            if is_col {
                (c1.min(c2), c1.max(c2))
            } else {
                (r1.min(r2), r1.max(r2))
            }
        })
        .collect();
    intervals.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals {
        if let Some(last) = merged.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }
    merged
}

/// 统计已选行/列区间中的总数、区间数、可见数与隐藏数（O(intervals + hidden_intervals)，不逐行扫描百万行）。
pub(crate) fn compute_head_selection_metrics(
    sh: &sheetcore::Sheet,
    rects: &[(u32, u32, u32, u32)],
    is_col: bool,
) -> (u32, usize, u32, u32) {
    let intervals = selected_axis_intervals(rects, is_col);
    let interval_count = intervals.len();
    let total: u64 = intervals
        .iter()
        .map(|&(lo, hi)| u64::from(hi - lo) + 1)
        .sum();
    let axis = if is_col { &sh.cols } else { &sh.rows };
    let count_zero_in = |lo: u32, hi: u32| -> u64 {
        let mut z = 0u64;
        if axis.default_size() > 0.0 {
            let spans = axis.spans();
            let k = spans.partition_point(|s| s.end < lo);
            for sp in &spans[k..] {
                if sp.start > hi {
                    break;
                }
                if sp.size <= 0.0 {
                    z += u64::from(sp.end.min(hi) - sp.start.max(lo)) + 1;
                }
            }
        } else {
            let mut cur = lo;
            let spans = axis.spans();
            let k = spans.partition_point(|s| s.end < lo);
            for sp in &spans[k..] {
                if sp.start > hi {
                    break;
                }
                if sp.start > cur {
                    z += u64::from(sp.start - cur);
                }
                let s = sp.start.max(lo);
                let e = sp.end.min(hi);
                if sp.size <= 0.0 {
                    z += u64::from(e - s) + 1;
                }
                if e >= hi {
                    cur = hi.saturating_add(1);
                    break;
                }
                cur = e.saturating_add(1);
            }
            if cur <= hi {
                z += u64::from(hi - cur) + 1;
            }
        }
        z
    };
    let mut hidden: u64 = 0;
    for &(lo, hi) in &intervals {
        if is_col {
            // 隐藏列 = hidden_cols ∪ zero-width cols（避免双计：仅在 complement_in 内计 0 宽列）
            let vis_after_flag = sh.hidden_cols.complement_in(lo, hi);
            let vis_flag_cnt: u64 = vis_after_flag
                .iter()
                .map(|&(a, b)| u64::from(b - a) + 1)
                .sum();
            let flag_hidden = (u64::from(hi - lo) + 1).saturating_sub(vis_flag_cnt);
            let zero_hidden: u64 = vis_after_flag
                .iter()
                .map(|&(a, b)| count_zero_in(a, b))
                .sum();
            hidden += flag_hidden + zero_hidden;
        } else {
            let after_filter = sh.hidden_rows.complement_in(lo, hi);
            let mut vis_after_flags = Vec::with_capacity(after_filter.len());
            if sh.hidden_rows_user.is_empty() {
                vis_after_flags = after_filter;
            } else {
                for (a, b) in after_filter {
                    vis_after_flags.extend(sh.hidden_rows_user.complement_in(a, b));
                }
            }
            let vis_flag_cnt: u64 = vis_after_flags
                .iter()
                .map(|&(a, b)| u64::from(b - a) + 1)
                .sum();
            let flag_hidden = (u64::from(hi - lo) + 1).saturating_sub(vis_flag_cnt);
            let zero_hidden: u64 = vis_after_flags
                .iter()
                .map(|&(a, b)| count_zero_in(a, b))
                .sum();
            hidden += flag_hidden + zero_hidden;
        }
    }
    let total_u32 = total.min(u64::from(u32::MAX)) as u32;
    let hidden_u32 = hidden.min(total).min(u64::from(u32::MAX)) as u32;
    let visible_u32 = total_u32.saturating_sub(hidden_u32);
    (total_u32, interval_count, visible_u32, hidden_u32)
}

/// 计算当前选区在行/列轴上的分级显示能力：`(所选区间是否含分级, 当前表是否存在任何分级)`。
pub(crate) fn head_selection_outline_caps(
    sh: &sheetcore::Sheet,
    rects: &[(u32, u32, u32, u32)],
    is_col: bool,
) -> (bool, bool) {
    let has_any = !sh.row_levels.is_empty() || !sh.col_levels.is_empty();
    let levels = if is_col { &sh.col_levels } else { &sh.row_levels };
    if levels.is_empty() {
        return (false, has_any);
    }
    let intervals = selected_axis_intervals(rects, is_col);
    let has_sel = levels.keys().any(|&k| {
        let pos = intervals.partition_point(|&(_, hi)| hi < k);
        intervals.get(pos).is_some_and(|&(lo, hi)| k >= lo && k <= hi)
    });
    (has_sel, has_any)
}

/// 行号 / 列标右键菜单灰态与动态条目计算所需的只读上下文快照。
#[derive(Clone, Debug)]
pub(crate) struct HeadCtxMenuInput {
    pub(crate) is_col: bool,
    pub(crate) clicked_idx: u32,
    pub(crate) blocked: bool,
    pub(crate) can_filter: bool,
    pub(crate) can_sort: bool,
    pub(crate) paste_ok: bool,
    pub(crate) del_note_ok: bool,
    pub(crate) del_dv_ok: bool,
    pub(crate) del_link_ok: bool,
    pub(crate) del_obj_ok: bool,
    pub(crate) can_hide: bool,
    pub(crate) can_unhide: bool,
    pub(crate) clip_insert: Option<HeadClipInsertKind>,
    pub(crate) current_freeze: Option<(u32, u32)>,
    pub(crate) has_filter: bool,
    pub(crate) filter_has_criteria: bool,
    pub(crate) has_selected_outline: bool,
    pub(crate) has_any_outline: bool,
    pub(crate) can_insert_after: bool,
    pub(crate) summary: HeadSelectionSummary,
}

impl HeadCtxMenuInput {
    pub(crate) fn default_for(is_col: bool) -> Self {
        Self {
            is_col,
            clicked_idx: 0,
            blocked: false,
            can_filter: true,
            can_sort: true,
            paste_ok: true,
            del_note_ok: false,
            del_dv_ok: false,
            del_link_ok: false,
            del_obj_ok: false,
            can_hide: true,
            can_unhide: false,
            clip_insert: None,
            current_freeze: None,
            has_filter: false,
            filter_has_criteria: false,
            has_selected_outline: false,
            has_any_outline: false,
            can_insert_after: true,
            summary: HeadSelectionSummary {
                total_selected: 1,
                interval_count: 1,
                visible_selected: 1,
                hidden_selected: 0,
                calculating: false,
                items: Vec::new(),
                copy_all: String::new(),
            },
        }
    }
}

/// 计算当前行/列单选区是否允许执行「隐藏」与「取消隐藏」。
pub(crate) fn compute_head_hide_caps(
    sh: &sheetcore::Sheet,
    sel_rect: (u32, u32, u32, u32),
    is_col: bool,
    blocked: bool,
) -> (bool, bool) {
    compute_head_hide_caps_multi(sh, &[sel_rect], is_col, blocked)
}

/// 计算多选区（含 Ctrl 不连续多选）下是否允许执行「隐藏」与「取消隐藏」。
pub(crate) fn compute_head_hide_caps_multi(
    sh: &sheetcore::Sheet,
    rects: &[(u32, u32, u32, u32)],
    is_col: bool,
    blocked: bool,
) -> (bool, bool) {
    let intervals = selected_axis_intervals(rects, is_col);
    if intervals.is_empty() {
        return (false, false);
    }
    let limit: usize = if is_col { 16_384 } else { 1_048_576 };
    let max_idx: u32 = if is_col { 16_383 } else { 1_048_575 };
    let mut newly_hidden: usize = 0;
    let mut total_selected: usize = 0;
    for &(lo, hi) in &intervals {
        total_selected = total_selected.saturating_add((hi - lo) as usize + 1);
        let vis = if is_col {
            sh.hidden_cols.complement_in(lo, hi)
        } else {
            sh.hidden_rows_user.complement_in(lo, hi)
        };
        for (a, b) in vis {
            newly_hidden = newly_hidden.saturating_add((b - a) as usize + 1);
        }
    }
    let cur_hidden = if is_col {
        sh.hidden_cols.len()
    } else {
        sh.hidden_rows_user.len()
    };
    let can_hide = !blocked
        && total_selected < limit
        && cur_hidden.saturating_add(newly_hidden) < limit;
    let can_unhide = !blocked
        && intervals.iter().any(|&(a, b)| {
            let lo = a.saturating_sub(1);
            let hi = b.saturating_add(1).min(max_idx);
            if is_col {
                sh.hidden_cols.intersects_range(lo, hi)
                    || axis_has_zero_in_range(&sh.cols, lo, hi)
            } else {
                sh.hidden_rows_user.intersects_range(lo, hi)
                    || axis_has_zero_in_range(&sh.rows, lo, hi)
            }
        });
    (can_hide, can_unhide)
}

fn format_head_selection_caption(is_col: bool, summary: &HeadSelectionSummary) -> String {
    let en = crate::i18n::is_en();
    let total = summary.total_selected.max(1);
    let vis = summary.visible_selected;
    let hid = summary.hidden_selected;
    let areas = summary.interval_count;
    if en {
        let unit = if is_col {
            if total == 1 { "col" } else { "cols" }
        } else if total == 1 {
            "row"
        } else {
            "rows"
        };
        let prefix = if areas > 1 {
            format!("{areas} areas · {total} {unit}")
        } else {
            format!("Selected {total} {unit}")
        };
        if hid > 0 {
            format!("{prefix} ({vis} vis, {hid} hidden)")
        } else {
            prefix
        }
    } else {
        let unit = if is_col { "列" } else { "行" };
        let prefix = if areas > 1 {
            format!("已选 {areas} 处，共 {total} {unit}")
        } else {
            format!("已选 {total} {unit}")
        };
        if hid > 0 {
            format!("{prefix}（可见 {vis}，隐藏 {hid}）")
        } else {
            prefix
        }
    }
}

fn build_head_stat_strip(is_col: bool, summary: &HeadSelectionSummary) -> HeadStatStrip {
    let p = crate::i18n::pick;
    let title = if is_col {
        p("列统计", "Column Stats")
    } else {
        p("行统计", "Row Stats")
    };
    let caption = format_head_selection_caption(is_col, summary);
    let header_text = format!("{title} · {caption}");
    // 芯片按高频优先顺序选取最多 3 项：求和(8)、平均值(1)、计数(2)
    let mut chips = Vec::new();
    if !summary.calculating {
        for wanted_bit in [8u8, 1u8, 2u8] {
            if let Some(item) = summary.items.iter().find(|it| it.bit == wanted_bit) {
                chips.push((
                    item.label.to_string(),
                    item.display_value.clone(),
                    item.copy_value.clone(),
                    CtxAct::HeadCopyStat {
                        is_col,
                        bit: item.bit,
                    },
                ));
            }
        }
    }
    HeadStatStrip {
        is_col,
        header_text,
        calculating: summary.calculating,
        chips,
    }
}

fn build_head_stats_children(input: &HeadCtxMenuInput) -> Vec<CtxRow> {
    let p = crate::i18n::pick;
    let is_col = input.is_col;
    let mut kids = Vec::new();
    let count_caption = format_head_selection_caption(is_col, &input.summary);
    kids.push(CtxRow::item(
        count_caption,
        Some(Icon::Sum),
        p("复制", "Copy"),
        CtxAct::HeadCopyStat { is_col, bit: 0 },
    ));
    if input.summary.calculating {
        kids.push(
            CtxRow::item(
                p("统计计算中…", "Calculating stats…"),
                None,
                "",
                CtxAct::HeadCopyStat { is_col, bit: 0 },
            )
            .with_enabled(false),
        );
    } else {
        // 统一展示顺序：求和 / 平均值 / 计数 / 数值计数 / 最大值 / 最小值
        for bit in [8u8, 1u8, 2u8, 4u8, 32u8, 16u8] {
            if let Some(item) = input.summary.items.iter().find(|it| it.bit == bit) {
                kids.push(CtxRow::item(
                    format!("{}: {}", item.label, item.display_value),
                    None,
                    p("复制", "Copy"),
                    CtxAct::HeadCopyStat { is_col, bit },
                ));
            }
        }
        if !input.summary.copy_all.is_empty() {
            kids.push(CtxRow::item(
                p("复制全部统计结果", "Copy All Stats"),
                Some(Icon::Copy),
                "",
                CtxAct::HeadCopyStat { is_col, bit: 255 },
            ));
        }
    }
    kids.push(CtxRow::sep());
    let (primary_target, primary_prefix, secondary_target, secondary_prefix) = if is_col {
        (
            HeadStatTarget::InsertSummaryColRight,
            p("右侧插入汇总列", "Insert Summary Col"),
            HeadStatTarget::AppendColSummaryBelow,
            p("底部添加列汇总", "Append Col Summary"),
        )
    } else {
        (
            HeadStatTarget::InsertSummaryRowBelow,
            p("下方插入汇总行", "Insert Summary Row"),
            HeadStatTarget::AppendRowSummaryRight,
            p("右侧添加行汇总", "Append Row Summary"),
        )
    };
    for func in [
        HeadStatFunc::Sum,
        HeadStatFunc::Average,
        HeadStatFunc::Count,
        HeadStatFunc::Max,
        HeadStatFunc::Min,
    ] {
        kids.push(CtxRow::item(
            format!("{primary_prefix} · {}", func.menu_title()),
            Some(Icon::Fx),
            "",
            CtxAct::HeadStatFormula(primary_target, func),
        ));
    }
    kids.push(CtxRow::sep());
    for func in [HeadStatFunc::Sum, HeadStatFunc::Average] {
        kids.push(CtxRow::item(
            format!("{secondary_prefix} · {}", func.menu_title()),
            Some(Icon::Sum),
            "",
            CtxAct::HeadStatFormula(secondary_target, func),
        ));
    }
    kids
}

fn build_head_freeze_row(input: &HeadCtxMenuInput) -> CtxRow {
    let p = crate::i18n::pick;
    let en = crate::i18n::is_en();
    let idx = input.clicked_idx;
    let max_freeze = if input.is_col {
        crate::structural_ops::MAX_FREEZE_COLS
    } else {
        crate::structural_ops::MAX_FREEZE_ROWS
    };
    let target = idx.saturating_add(1);
    let can_freeze = target <= max_freeze;
    let freeze_act = if input.is_col {
        CtxAct::FreezeToCol
    } else {
        CtxAct::FreezeToRow
    };
    let freeze_label: Cow<'static, str> = if input.is_col {
        let col = sheetcore::model::col_label(idx);
        if en {
            Cow::Owned(format!("Freeze through Col {col}"))
        } else {
            Cow::Owned(format!("冻结至 {col} 列"))
        }
    } else if en {
        Cow::Owned(format!("Freeze through Row {target}"))
    } else {
        Cow::Owned(format!("冻结至第 {target} 行"))
    };
    let unfreeze_label = p("取消冻结窗格", "Unfreeze Panes");
    let exact_same_freeze = if input.is_col {
        input.current_freeze == Some((0, target))
    } else {
        input.current_freeze == Some((target, 0))
    };
    if exact_same_freeze {
        CtxRow::item(unfreeze_label, Some(Icon::Pin), "", CtxAct::UnfreezePanes)
    } else if input.current_freeze.is_some() {
        CtxRow::split(
            freeze_label.clone(),
            Some(Icon::Pin),
            "",
            freeze_act,
            vec![
                CtxRow::item(freeze_label, Some(Icon::Pin), "", freeze_act)
                    .with_enabled(can_freeze),
                CtxRow::item(unfreeze_label, None, "", CtxAct::UnfreezePanes),
            ],
        )
        .with_enabled(can_freeze || input.current_freeze.is_some())
    } else {
        CtxRow::item(freeze_label, Some(Icon::Pin), "", freeze_act).with_enabled(can_freeze)
    }
}

/// 动态构建行号 / 列标右键菜单与各行灰态（对齐 WPS 表格增强体验）
pub(crate) fn build_head_ctx_menu_rows(input: &HeadCtxMenuInput) -> Vec<CtxRow> {
    let p = crate::i18n::pick;
    let en = crate::i18n::is_en();
    let is_col = input.is_col;
    let size_label = if is_col { p("列宽…", "Column Width…") } else { p("行高…", "Row Height…") };
    let fit_label = if is_col { p("最适合的列宽", "AutoFit Column Width") } else { p("最适合的行高", "AutoFit Row Height") };
    let size_act = if is_col { CtxAct::SetColWidth } else { CtxAct::SetRowHeight };
    let fit_act = if is_col { CtxAct::AutofitCols } else { CtxAct::AutofitRows };
    let hide_act = if is_col { CtxAct::HideCols } else { CtxAct::HideRows };
    let unhide_act = if is_col { CtxAct::UnhideCols } else { CtxAct::UnhideRows };
    let ins_before_act = if is_col { CtxAct::InsertCols } else { CtxAct::InsertRows };
    let ins_after_act = if is_col { CtxAct::InsertColsRight } else { CtxAct::InsertRowsBelow };
    let del_act = if is_col { CtxAct::DeleteCols } else { CtxAct::DeleteRows };
    let del_empty_act = if is_col { CtxAct::DeleteEmptyCols } else { CtxAct::DeleteEmptyRows };
    let group_act = if is_col { CtxAct::GroupCols } else { CtxAct::GroupRows };
    let ungroup_act = if is_col { CtxAct::UngroupCols } else { CtxAct::UngroupRows };

    let mut rows = vec![
        CtxRow::item(p("剪切", "Cut"), Some(Icon::Cut), "Ctrl+X", CtxAct::Cut),
        CtxRow::item(p("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
        CtxRow::item(p("粘贴", "Paste"), Some(Icon::Paste), "Ctrl+V", CtxAct::Paste),
        CtxRow::paste_strip(),
        CtxRow::sep(),
        CtxRow::item(p("选择性粘贴…", "Paste Special…"), None, "Ctrl+Alt+V", CtxAct::PasteSpecial),
    ];

    if let Some(clip_kind) = input.clip_insert {
        let (label, act): (Cow<'static, str>, CtxAct) = match clip_kind {
            HeadClipInsertKind::CopiedRows(n) => (
                if n > 1 {
                    if en { Cow::Owned(format!("Insert Copied {n} Rows")) } else { Cow::Owned(format!("插入已复制的 {n} 行")) }
                } else {
                    Cow::Borrowed(p("插入已复制的行", "Insert Copied Row"))
                },
                CtxAct::InsertCopiedRows,
            ),
            HeadClipInsertKind::CutRows(n) => (
                if n > 1 {
                    if en { Cow::Owned(format!("Insert Cut {n} Rows")) } else { Cow::Owned(format!("插入已剪切的 {n} 行")) }
                } else {
                    Cow::Borrowed(p("插入已剪切的行", "Insert Cut Row"))
                },
                CtxAct::InsertCopiedRows,
            ),
            HeadClipInsertKind::CopiedCols(n) => (
                if n > 1 {
                    if en { Cow::Owned(format!("Insert Copied {n} Cols")) } else { Cow::Owned(format!("插入已复制的 {n} 列")) }
                } else {
                    Cow::Borrowed(p("插入已复制的列", "Insert Copied Column"))
                },
                CtxAct::InsertCopiedCols,
            ),
            HeadClipInsertKind::CutCols(n) => (
                if n > 1 {
                    if en { Cow::Owned(format!("Insert Cut {n} Cols")) } else { Cow::Owned(format!("插入已剪切的 {n} 列")) }
                } else {
                    Cow::Borrowed(p("插入已剪切的列", "Insert Cut Column"))
                },
                CtxAct::InsertCopiedCols,
            ),
        };
        rows.push(CtxRow::item(label, Some(Icon::Paste), "", act));
    }

    rows.push(CtxRow::sep());
    rows.push(
        CtxRow::item(
            if is_col { p("在左侧插入", "Insert Left") } else { p("在上方插入", "Insert Above") },
            Some(Icon::Plus),
            "",
            ins_before_act,
        )
        .with_inline_count(if is_col {
            CtxInlineCount::Cols
        } else {
            CtxInlineCount::Rows
        }),
    );
    rows.push(
        CtxRow::item(
            if is_col { p("在右侧插入", "Insert Right") } else { p("在下方插入", "Insert Below") },
            Some(Icon::Plus),
            "",
            ins_after_act,
        )
        .with_inline_count(if is_col {
            CtxInlineCount::ColsRight
        } else {
            CtxInlineCount::RowsBelow
        }),
    );
    let max_axis = if is_col {
        sheetcore::sync::MAX_COLS
    } else {
        sheetcore::sync::MAX_ROWS
    };
    if input.summary.total_selected >= 2 && input.summary.total_selected < max_axis {
        rows.push(CtxRow::item(
            if is_col {
                p("隔列插入空列", "Insert Blank Col Between")
            } else {
                p("隔行插入空行", "Insert Blank Row Between")
            },
            Some(Icon::Plus),
            "",
            if is_col {
                CtxAct::InsertInterleavedCols
            } else {
                CtxAct::InsertInterleavedRows
            },
        ));
    }
    rows.push(CtxRow::split(
        p("删除", "Delete"),
        Some(Icon::DeleteCell),
        "",
        del_act,
        vec![
            CtxRow::item(
                if is_col { p("删除所选列", "Delete Selected Columns") } else { p("删除所选行", "Delete Selected Rows") },
                Some(Icon::DeleteCell),
                "",
                del_act,
            ),
            CtxRow::item(
                if is_col { p("删除空列", "Delete Blank Columns") } else { p("删除空行", "Delete Blank Rows") },
                Some(Icon::Eraser),
                "",
                del_empty_act,
            ),
        ],
    ));
    rows.push(CtxRow::split(
        p("清除内容", "Clear Contents"),
        Some(Icon::Eraser),
        "Delete",
        CtxAct::ClearContents,
        ctx_clear_children(),
    ));

    rows.push(CtxRow::sep());
    if input.summary.total_selected >= 2 {
        rows.push(CtxRow::stat_strip(build_head_stat_strip(is_col, &input.summary)));
    }
    rows.push(CtxRow::parent(
        if is_col { p("列统计", "Column Stats") } else { p("行统计", "Row Stats") },
        Some(Icon::Sum),
        build_head_stats_children(input),
    ));

    if is_col {
        rows.push(CtxRow::sep());
        rows.push(CtxRow::parent(
            p("排序", "Sort"),
            Some(Icon::SortAsc),
            vec![
                CtxRow::item(p("升序", "Sort A to Z"), Some(Icon::SortAsc), "", CtxAct::HeadSortAsc),
                CtxRow::item(p("降序", "Sort Z to A"), Some(Icon::SortDesc), "", CtxAct::HeadSortDesc),
                CtxRow::item(p("自定义排序…", "Custom Sort…"), None, "", CtxAct::SortCustom),
            ],
        ));
        if input.has_filter {
            rows.push(CtxRow::parent(
                p("筛选", "Filter"),
                Some(Icon::Filter),
                vec![
                    CtxRow::item(p("清除筛选条件", "Clear Filter"), None, "", CtxAct::ClearFilter),
                    CtxRow::item(p("重新应用", "Reapply"), None, "", CtxAct::ReapplyFilter),
                    CtxRow::item(p("关闭筛选", "Turn Off Filter"), None, "", CtxAct::DisableFilter),
                ],
            ));
        } else {
            rows.push(CtxRow::item(
                p("筛选", "Filter"),
                Some(Icon::Filter),
                "Ctrl+Shift+L",
                CtxAct::ToggleFilter,
            ));
        }
    }

    rows.push(CtxRow::sep());
    rows.push(CtxRow::item(size_label, None, "", size_act));
    rows.push(CtxRow::item(fit_label, None, "", fit_act));
    rows.push(CtxRow::item(p("隐藏", "Hide"), Some(Icon::EyeOff), "", hide_act));
    rows.push(CtxRow::item(p("取消隐藏", "Unhide"), Some(Icon::Eye), "", unhide_act));
    rows.push(build_head_freeze_row(input));
    rows.push(CtxRow::split(
        if is_col { p("组合列", "Group Columns") } else { p("组合行", "Group Rows") },
        Some(Icon::GroupRows),
        "",
        group_act,
        vec![
            CtxRow::item(
                if is_col { p("组合列", "Group Columns") } else { p("组合行", "Group Rows") },
                Some(Icon::GroupRows),
                "",
                group_act,
            ),
            CtxRow::item(
                if is_col { p("取消组合列", "Ungroup Columns") } else { p("取消组合行", "Ungroup Rows") },
                Some(Icon::UngroupRows),
                "",
                ungroup_act,
            ),
            CtxRow::item(
                p("清除分级显示", "Clear Outline"),
                None,
                "",
                CtxAct::ClearOutline,
            ),
        ],
    ));
    rows.push(CtxRow::sep());
    rows.push(CtxRow::item(
        p("设置单元格格式…", "Format Cells…"),
        Some(Icon::FontColor),
        "Ctrl+1",
        CtxAct::FormatCells,
    ));

    let apply_act = |act: CtxAct| -> bool {
        match act {
            CtxAct::Copy | CtxAct::HeadCopyStat { .. } => true,
            CtxAct::Paste | CtxAct::PasteValuesVisible | CtxAct::PasteSpecial => input.paste_ok,
            CtxAct::InsertRowsBelow
            | CtxAct::InsertRowsBelowCount(_)
            | CtxAct::InsertColsRight
            | CtxAct::InsertColsRightCount(_) => !input.blocked && input.can_insert_after,
            CtxAct::InsertInterleavedRows => {
                !input.blocked
                    && input.summary.total_selected >= 2
                    && input.summary.total_selected <= 50_000
            }
            CtxAct::InsertInterleavedCols => {
                !input.blocked
                    && input.summary.total_selected >= 2
                    && input.summary.total_selected <= 16_000
            }
            CtxAct::HideCols | CtxAct::HideRows => input.can_hide,
            CtxAct::UnhideCols | CtxAct::UnhideRows => input.can_unhide,
            CtxAct::UngroupRows | CtxAct::UngroupCols => !input.blocked && input.has_selected_outline,
            CtxAct::ClearOutline => !input.blocked && input.has_any_outline,
            CtxAct::ClearComments => input.del_note_ok,
            CtxAct::ClearValidation => input.del_dv_ok,
            CtxAct::ClearHyperlinks => input.del_link_ok,
            CtxAct::DeletePicturesAndTextBoxes => input.del_obj_ok,
            CtxAct::HeadSortAsc | CtxAct::HeadSortDesc | CtxAct::SortCustom => input.can_sort,
            CtxAct::ToggleFilter | CtxAct::DisableFilter => input.can_filter,
            CtxAct::ClearFilter | CtxAct::ReapplyFilter => {
                input.filter_has_criteria && input.can_filter
            }
            _ => !input.blocked,
        }
    };

    for row in &mut rows {
        if row.is_sep() || row.stat_strip.is_some() {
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
                    kid.enabled = kid.enabled && apply_act(a);
                }
            }
            let kids_ok = row.children.iter().any(|k| !k.is_sep() && k.enabled);
            let main_ok = row.act.is_some_and(apply_act);
            row.enabled = row.enabled && (main_ok || kids_ok);
        } else if let Some(a) = row.act {
            row.enabled = row.enabled && apply_act(a);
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
    build_tab_ctx_menu_rows_with_group(wb, struct_ok, vis_ok, false)
}

/// 动态计算工作表标签右键菜单各行灰态（含工作表成组态）。
pub(crate) fn build_tab_ctx_menu_rows_with_group(
    wb: &sheetcore::Workbook,
    struct_ok: bool,
    vis_ok: bool,
    is_grouped: bool,
) -> Vec<CtxRow> {
    let visible_sheets = wb.sheets.iter().filter(|s| !s.is_hidden()).count();
    let any_hidden = wb.sheets.iter().any(|s| s.hidden && !s.very_hidden);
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
                CtxAct::SelectAllSheets => visible_sheets > 1,
                CtxAct::UngroupSheets => is_grouped,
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
    InsertAxisMulti { is_col: bool, after: bool, count: Option<u32> },
    InsertInterleavedAxis { is_col: bool },
    InsertCopiedAxis { is_col: bool },
    ShiftCells { insert: bool, shift_left: bool },
    DeleteRowsRange { r1: u32, r2: u32 },
    DeleteAxisIntervals { is_col: bool, intervals: Vec<(u32, u32)> },
    DeleteEmptyRowsInSel,
    DeleteEmptyColsInSel,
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
    OpenDataTool(&'static str),
    InvokeAiQuickAction(crate::ai_quick_actions::AiQuickKind),
    OpenHyperlinkAtSel,
    OpenHyperlinkDialog,
    PreviewCellImageAtSel,
    FloatCellImagesInSel { clear_source: bool },
    SaveCellImageAtSel,
    OpenBatchImageConvert,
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
    SetAxisHiddenIntervals { is_col: bool, intervals: Vec<(u32, u32)>, hidden: bool },
    FreezeToAxis { is_col: bool, idx: u32 },
    UnfreezePanes,
    GroupAxis { is_col: bool },
    UngroupAxis { is_col: bool },
    ClearOutline,
    HeadCopyStat { is_col: bool, bit: u8 },
    HeadStatFormula { target: HeadStatTarget, func: HeadStatFunc },
    InsertSheetAfter(usize),
    DeleteSheet(usize),
    DuplicateSheet(usize),
    HideCurrentSheet,
    SelectAllSheets,
    UngroupSheets,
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
    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        vec![self.sel_rect()]
    }
    fn switch_sheet_view(&mut self, idx: usize) -> bool;
    fn exec_op(&mut self, op: CtxHostOp, ctx: &egui::Context);
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String>;
}

/// 功能区主按钮、键提示和 Ctrl +/- 共用。仅完整行列自带方向，普通单段需明确选择。
pub(crate) fn run_selected_axis(host: &mut impl CtxMenuHost, insert: bool, ctx: &egui::Context) {
    use sheetcore::sync::{MAX_COLS, MAX_ROWS};
    let rects = host.sel_rects();
    let cols = rects.iter().all(|&(r1, _, r2, _)| r1 == 0 && r2 == MAX_ROWS - 1);
    let rows = rects.iter().all(|&(_, c1, _, c2)| c1 == 0 && c2 == MAX_COLS - 1);
    let act = match (cols, rows) {
        (true, false) => if insert { CtxAct::InsertCols } else { CtxAct::DeleteCols },
        (false, true) => if insert { CtxAct::InsertRows } else { CtxAct::DeleteRows },
        (false, false) if rects.len() == 1 => {
            host.ctx_mut().cell_sheet.shift_cells_dlg = Some(ShiftCellsDlg {
                insert,
                choice: if insert { 1 } else { 0 },
            });
            return;
        }
        (false, false) => {
            *host.ctx_mut().status = crate::i18n::pick(
                "不连续选区请明确选择整行或整列",
                "For separate ranges, select entire rows or entire columns.",
            ).into();
            return;
        }
        (true, true) => {
            *host.ctx_mut().status = crate::i18n::pick(
                "已选中整个工作表，请缩小选区后再操作",
                "The entire sheet is selected. Select a smaller range.",
            ).into();
            return;
        }
    };
    run_ctx_menu_action(host, act, 0, ctx);
}

/// 执行右键菜单动作（所有跨宿主调用前均释放 `ctx_mut()` 短生命周期借用）。
pub(crate) fn run_ctx_menu_action(
    host: &mut impl CtxMenuHost,
    act: CtxAct,
    idx: usize,
    ctx: &egui::Context,
) {
    let (r1, c1, r2, c2) = host.sel_rect();
    let rects = host.sel_rects();
    let row_intervals = selected_axis_intervals(&rects, false);
    let col_intervals = selected_axis_intervals(&rects, true);
    // 明确的菜单命令和 F4 也不能把另一轴的全跨度解释成删除整张表。
    if (matches!(act, CtxAct::DeleteRows | CtxAct::InsertRows)
        && row_intervals.as_slice() == [(0, sheetcore::sync::MAX_ROWS - 1)])
        || (matches!(act, CtxAct::DeleteCols | CtxAct::InsertCols)
            && col_intervals.as_slice() == [(0, sheetcore::sync::MAX_COLS - 1)])
    {
        *host.ctx_mut().status = crate::i18n::pick(
            "操作会涉及工作表的全部行或全部列，请缩小选区",
            "This would affect every row or column. Select a smaller range.",
        ).into();
        return;
    }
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
        CtxAct::InsertRows => {
            if row_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::InsertAxisMulti {
                        is_col: false,
                        after: false,
                        count: None,
                    },
                    ctx,
                );
            } else {
                let (lo, hi) = row_intervals.first().copied().unwrap_or((r1, r2));
                host.exec_op(
                    CtxHostOp::Structural(sheetcore::structural::Structural::InsertRows {
                        at: lo,
                        n: hi - lo + 1,
                    }),
                    ctx,
                );
            }
        }
        CtxAct::InsertCols => {
            if col_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::InsertAxisMulti {
                        is_col: true,
                        after: false,
                        count: None,
                    },
                    ctx,
                );
            } else {
                let (lo, hi) = col_intervals.first().copied().unwrap_or((c1, c2));
                host.exec_op(
                    CtxHostOp::Structural(sheetcore::structural::Structural::InsertCols {
                        at: lo,
                        n: hi - lo + 1,
                    }),
                    ctx,
                );
            }
        }
        CtxAct::InsertRowsCount(n) => {
            let clamped = n.clamp(1, sheetcore::sync::MAX_ROWS);
            if row_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::InsertAxisMulti {
                        is_col: false,
                        after: false,
                        count: Some(clamped),
                    },
                    ctx,
                );
            } else {
                let lo = row_intervals.first().map_or(r1, |&(a, _)| a);
                host.exec_op(
                    CtxHostOp::Structural(sheetcore::structural::Structural::InsertRows {
                        at: lo,
                        n: clamped,
                    }),
                    ctx,
                );
            }
        }
        CtxAct::InsertColsCount(n) => {
            let clamped = n.clamp(1, sheetcore::sync::MAX_COLS);
            if col_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::InsertAxisMulti {
                        is_col: true,
                        after: false,
                        count: Some(clamped),
                    },
                    ctx,
                );
            } else {
                let lo = col_intervals.first().map_or(c1, |&(a, _)| a);
                host.exec_op(
                    CtxHostOp::Structural(sheetcore::structural::Structural::InsertCols {
                        at: lo,
                        n: clamped,
                    }),
                    ctx,
                );
            }
        }
        CtxAct::InsertRowsBelow => {
            if row_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::InsertAxisMulti {
                        is_col: false,
                        after: true,
                        count: None,
                    },
                    ctx,
                );
            } else {
                let (lo, hi) = row_intervals.first().copied().unwrap_or((r1, r2));
                if let Some(at) = hi.checked_add(1).filter(|&v| v < sheetcore::sync::MAX_ROWS) {
                    host.exec_op(
                        CtxHostOp::Structural(sheetcore::structural::Structural::InsertRows {
                            at,
                            n: hi - lo + 1,
                        }),
                        ctx,
                    );
                } else {
                    *host.ctx_mut().status = "已到达工作表底部边界，无法在下方插入行".into();
                }
            }
        }
        CtxAct::InsertRowsBelowCount(n) => {
            let clamped = n.clamp(1, sheetcore::sync::MAX_ROWS);
            if row_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::InsertAxisMulti {
                        is_col: false,
                        after: true,
                        count: Some(clamped),
                    },
                    ctx,
                );
            } else {
                let hi = row_intervals.first().map_or(r2, |&(_, b)| b);
                if let Some(at) = hi.checked_add(1).filter(|&v| v < sheetcore::sync::MAX_ROWS) {
                    host.exec_op(
                        CtxHostOp::Structural(sheetcore::structural::Structural::InsertRows {
                            at,
                            n: clamped,
                        }),
                        ctx,
                    );
                } else {
                    *host.ctx_mut().status = "已到达工作表底部边界，无法在下方插入行".into();
                }
            }
        }
        CtxAct::InsertColsRight => {
            if col_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::InsertAxisMulti {
                        is_col: true,
                        after: true,
                        count: None,
                    },
                    ctx,
                );
            } else {
                let (lo, hi) = col_intervals.first().copied().unwrap_or((c1, c2));
                if let Some(at) = hi.checked_add(1).filter(|&v| v < sheetcore::sync::MAX_COLS) {
                    host.exec_op(
                        CtxHostOp::Structural(sheetcore::structural::Structural::InsertCols {
                            at,
                            n: hi - lo + 1,
                        }),
                        ctx,
                    );
                } else {
                    *host.ctx_mut().status = "已到达工作表右侧边界，无法在右侧插入列".into();
                }
            }
        }
        CtxAct::InsertColsRightCount(n) => {
            let clamped = n.clamp(1, sheetcore::sync::MAX_COLS);
            if col_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::InsertAxisMulti {
                        is_col: true,
                        after: true,
                        count: Some(clamped),
                    },
                    ctx,
                );
            } else {
                let hi = col_intervals.first().map_or(c2, |&(_, b)| b);
                if let Some(at) = hi.checked_add(1).filter(|&v| v < sheetcore::sync::MAX_COLS) {
                    host.exec_op(
                        CtxHostOp::Structural(sheetcore::structural::Structural::InsertCols {
                            at,
                            n: clamped,
                        }),
                        ctx,
                    );
                } else {
                    *host.ctx_mut().status = "已到达工作表右侧边界，无法在右侧插入列".into();
                }
            }
        }
        CtxAct::InsertInterleavedRows => {
            host.exec_op(CtxHostOp::InsertInterleavedAxis { is_col: false }, ctx)
        }
        CtxAct::InsertInterleavedCols => {
            host.exec_op(CtxHostOp::InsertInterleavedAxis { is_col: true }, ctx)
        }
        CtxAct::InsertCopiedRows => {
            host.exec_op(CtxHostOp::InsertCopiedAxis { is_col: false }, ctx)
        }
        CtxAct::InsertCopiedCols => {
            host.exec_op(CtxHostOp::InsertCopiedAxis { is_col: true }, ctx)
        }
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
        CtxAct::DeleteRows => {
            if row_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::DeleteAxisIntervals {
                        is_col: false,
                        intervals: row_intervals,
                    },
                    ctx,
                );
            } else {
                let (r1, r2) = row_intervals.first().copied().unwrap_or((r1, r2));
                host.exec_op(CtxHostOp::DeleteRowsRange { r1, r2 }, ctx);
            }
        }
        CtxAct::DeleteCols => {
            if col_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::DeleteAxisIntervals {
                        is_col: true,
                        intervals: col_intervals,
                    },
                    ctx,
                );
            } else {
                let (lo, hi) = col_intervals.first().copied().unwrap_or((c1, c2));
                host.exec_op(
                    CtxHostOp::Structural(sheetcore::structural::Structural::DeleteCols {
                        at: lo,
                        n: hi - lo + 1,
                    }),
                    ctx,
                );
            }
        }
        CtxAct::DeleteEmptyRows => host.exec_op(CtxHostOp::DeleteEmptyRowsInSel, ctx),
        CtxAct::DeleteEmptyCols => host.exec_op(CtxHostOp::DeleteEmptyColsInSel, ctx),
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
        CtxAct::DiagonalHeader => host.exec_op(CtxHostOp::OpenDataTool("DiagonalHeader"), ctx),
        CtxAct::AiTranslateCells => host.exec_op(CtxHostOp::OpenDataTool("TranslateCells"), ctx),
        CtxAct::AiQuickExplain => host.exec_op(
            CtxHostOp::InvokeAiQuickAction(crate::ai_quick_actions::AiQuickKind::ExplainOrFixFormula),
            ctx,
        ),
        CtxAct::AiQuickClean => host.exec_op(
            CtxHostOp::InvokeAiQuickAction(crate::ai_quick_actions::AiQuickKind::CleanSelection),
            ctx,
        ),
        CtxAct::AiQuickSummarize => host.exec_op(
            CtxHostOp::InvokeAiQuickAction(crate::ai_quick_actions::AiQuickKind::SummarizeSelection),
            ctx,
        ),
        CtxAct::AiQuickAsk => host.exec_op(
            CtxHostOp::InvokeAiQuickAction(crate::ai_quick_actions::AiQuickKind::AskWithSelection),
            ctx,
        ),
        CtxAct::OpenHyperlink => host.exec_op(CtxHostOp::OpenHyperlinkAtSel, ctx),
        CtxAct::Hyperlink => host.exec_op(CtxHostOp::OpenHyperlinkDialog, ctx),
        CtxAct::PreviewCellImage => host.exec_op(CtxHostOp::PreviewCellImageAtSel, ctx),
        CtxAct::FloatCellImage => {
            host.exec_op(CtxHostOp::FloatCellImagesInSel { clear_source: true }, ctx)
        }
        CtxAct::ExtractCellImageToFloating => {
            host.exec_op(CtxHostOp::FloatCellImagesInSel { clear_source: false }, ctx)
        }
        CtxAct::SaveCellImageAs => host.exec_op(CtxHostOp::SaveCellImageAtSel, ctx),
        CtxAct::OpenBatchImageConvert => host.exec_op(CtxHostOp::OpenBatchImageConvert, ctx),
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
            if row_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::SetAxisHiddenIntervals {
                        is_col: false,
                        intervals: row_intervals,
                        hidden: true,
                    },
                    ctx,
                );
            } else {
                let (r1, r2) = row_intervals.first().copied().unwrap_or((r1, r2));
                host.exec_op(CtxHostOp::SetRowsHiddenUndoable { r1, r2, hidden: true }, ctx);
            }
        }
        CtxAct::UnhideRows => {
            if row_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::SetAxisHiddenIntervals {
                        is_col: false,
                        intervals: row_intervals,
                        hidden: false,
                    },
                    ctx,
                );
            } else {
                let (r1, r2) = row_intervals.first().copied().unwrap_or((r1, r2));
                host.exec_op(CtxHostOp::SetRowsHiddenUndoable { r1, r2, hidden: false }, ctx);
            }
        }
        CtxAct::HideCols => {
            if col_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::SetAxisHiddenIntervals {
                        is_col: true,
                        intervals: col_intervals,
                        hidden: true,
                    },
                    ctx,
                );
            } else {
                let (c1, c2) = col_intervals.first().copied().unwrap_or((c1, c2));
                host.exec_op(CtxHostOp::SetColsHiddenUndoable { c1, c2, hidden: true }, ctx);
            }
        }
        CtxAct::UnhideCols => {
            if col_intervals.len() > 1 {
                host.exec_op(
                    CtxHostOp::SetAxisHiddenIntervals {
                        is_col: true,
                        intervals: col_intervals,
                        hidden: false,
                    },
                    ctx,
                );
            } else {
                let (c1, c2) = col_intervals.first().copied().unwrap_or((c1, c2));
                host.exec_op(CtxHostOp::SetColsHiddenUndoable { c1, c2, hidden: false }, ctx);
            }
        }
        CtxAct::FreezeToRow => host.exec_op(
            CtxHostOp::FreezeToAxis {
                is_col: false,
                idx: idx as u32,
            },
            ctx,
        ),
        CtxAct::FreezeToCol => host.exec_op(
            CtxHostOp::FreezeToAxis {
                is_col: true,
                idx: idx as u32,
            },
            ctx,
        ),
        CtxAct::UnfreezePanes => host.exec_op(CtxHostOp::UnfreezePanes, ctx),
        CtxAct::GroupRows => host.exec_op(CtxHostOp::GroupAxis { is_col: false }, ctx),
        CtxAct::UngroupRows => host.exec_op(CtxHostOp::UngroupAxis { is_col: false }, ctx),
        CtxAct::GroupCols => host.exec_op(CtxHostOp::GroupAxis { is_col: true }, ctx),
        CtxAct::UngroupCols => host.exec_op(CtxHostOp::UngroupAxis { is_col: true }, ctx),
        CtxAct::ClearOutline => host.exec_op(CtxHostOp::ClearOutline, ctx),
        CtxAct::HeadSortAsc => host.exec_op(
            CtxHostOp::RequestSort {
                col: idx as u32,
                asc: true,
            },
            ctx,
        ),
        CtxAct::HeadSortDesc => host.exec_op(
            CtxHostOp::RequestSort {
                col: idx as u32,
                asc: false,
            },
            ctx,
        ),
        CtxAct::HeadCopyStat { is_col, bit } => {
            host.exec_op(CtxHostOp::HeadCopyStat { is_col, bit }, ctx)
        }
        CtxAct::HeadStatFormula(target, func) => {
            host.exec_op(CtxHostOp::HeadStatFormula { target, func }, ctx)
        }
        CtxAct::InsertSheet => host.exec_op(CtxHostOp::InsertSheetAfter(idx), ctx),
        CtxAct::DeleteSheet => host.exec_op(CtxHostOp::DeleteSheet(idx), ctx),
        CtxAct::RenameSheet => {
            let c = host.ctx_mut();
            if let Some(sheet) = c.wb.sheets.get(idx) {
                c.cell_sheet.rename_sheet = Some((sheet.identity, sheet.name.clone()));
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
        CtxAct::SelectAllSheets => host.exec_op(CtxHostOp::SelectAllSheets, ctx),
        CtxAct::UngroupSheets => host.exec_op(CtxHostOp::UngroupSheets, ctx),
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
            hyper_confirm_dlg: None,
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
        extra_rects: Vec<(u32, u32, u32, u32)>,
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
                extra_rects: Vec::new(),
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

        fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
            let mut out = vec![self.sel_rect()];
            out.extend_from_slice(&self.extra_rects);
            out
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
            can_filter: true,
            can_sort: true,
            paste_ok: true,
            merge_ok: true,
            unmerge_ok: false,
            del_note_ok: false,
            del_dv_ok: false,
            open_link_ok: false,
            del_link_ok: false,
            del_obj_ok: false,
            is_native_pivot: false,
            is_ext_pivot: false,
            pivot_sidebar_open: false,
            audit_active: false,
            has_formula: false,
            formula_is_error: false,
            cell_image_kind: CellImageCtxKind::None,
            can_edit_objects: true,
            in_collab: false,
            can_float_cells: true,
            room_lost: false,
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
            paste_ok: false,
            can_hide,
            can_unhide,
            ..HeadCtxMenuInput::default_for(false)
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

        run_ctx_menu_action(&mut host, CtxAct::InsertSheet, 2, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::InsertSheetAfter(2)));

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

    #[test]
    fn head_ctx_wps_metrics_menu_structure_and_dispatch() {
        // 1) selected_axis_intervals sorts & merges adjacent/overlapping disjoint rects
        let rects = vec![(5, 3, 6, 4), (1, 0, 2, 1), (3, 5, 3, 5), (10, 1, 10, 2)];
        assert_eq!(selected_axis_intervals(&rects, false), vec![(1, 3), (5, 6), (10, 10)]);
        assert_eq!(selected_axis_intervals(&rects, true), vec![(0, 5)]);

        // 2) compute_head_selection_metrics avoids double-counting filter + manual + zero-size
        let mut sh = sheetcore::Sheet::new("S1");
        sh.hidden_rows.insert_range(1, 2); // rows 1, 2 filtered
        sh.hidden_rows_user.insert_range(2, 3); // row 2 overlaps filter, row 3 manual
        sh.rows.set(3, 0.0); // row 3 overlaps manual
        sh.rows.set(4, 0.0); // row 4 zero-height only
        // Selected rows 0..=5 -> total 6, hidden = {1,2,3,4} = 4, visible = 2
        assert_eq!(
            compute_head_selection_metrics(&sh, &[(0, 0, 5, 0)], false),
            (6, 1, 2, 4)
        );
        sh.hidden_cols.insert_range(1, 2);
        sh.cols.set(2, 0.0); // overlap with hidden_cols
        sh.cols.set(4, 0.0); // zero-width only
        assert_eq!(
            compute_head_selection_metrics(&sh, &[(0, 0, 0, 2), (0, 4, 0, 5)], true),
            (5, 2, 2, 3)
        );

        // 3) Outline caps across disjoint selections
        sh.row_levels.insert(6, 1);
        assert_eq!(head_selection_outline_caps(&sh, &[(0, 0, 2, 0)], false), (false, true));
        assert_eq!(
            head_selection_outline_caps(&sh, &[(0, 0, 2, 0), (5, 0, 7, 0)], false),
            (true, true)
        );

        // 4) build_head_ctx_menu_rows dynamic entries: multi-select stat strip, clip insert, freeze, blocked mode
        let mut input = HeadCtxMenuInput::default_for(false);
        input.clicked_idx = 2;
        input.clip_insert = Some(HeadClipInsertKind::CopiedRows(2));
        input.current_freeze = Some((3, 0));
        input.summary = HeadSelectionSummary {
            total_selected: 3,
            interval_count: 2,
            visible_selected: 2,
            hidden_selected: 1,
            calculating: false,
            items: vec![
                crate::selection_stats::StatusStatItem { bit: 8, label: "求和", display_value: "30".into(), copy_value: "30".into() },
                crate::selection_stats::StatusStatItem { bit: 1, label: "平均值", display_value: "15".into(), copy_value: "15".into() },
                crate::selection_stats::StatusStatItem { bit: 2, label: "计数", display_value: "2".into(), copy_value: "2".into() },
            ],
            copy_all: "求和: 30".into(),
        };
        let rows = build_head_ctx_menu_rows(&input);
        assert!(rows.iter().any(|r| r.stat_strip.is_some()), "multi-select must include live stat strip");
        assert!(find_row(&rows, CtxAct::InsertRowsBelow).is_some());
        assert_eq!(
            find_row(&rows, CtxAct::InsertRowsBelow).and_then(|r| r.inline_count),
            Some(CtxInlineCount::RowsBelow)
        );
        assert!(find_row(&rows, CtxAct::InsertInterleavedRows).is_some());
        assert!(find_row(&rows, CtxAct::InsertCopiedRows).is_some());
        assert!(find_row(&rows, CtxAct::DeleteEmptyRows).is_some());
        assert!(find_row(&rows, CtxAct::UnfreezePanes).is_some(), "matching freeze flips to UnfreezePanes");
        assert!(find_row(&rows, CtxAct::HeadStatFormula(HeadStatTarget::InsertSummaryRowBelow, HeadStatFunc::Sum)).is_some());
        assert!(find_row(&rows, CtxAct::HeadStatFormula(HeadStatTarget::AppendRowSummaryRight, HeadStatFunc::Sum)).is_some());

        // Blocked mode disables edits & formula generation, keeps read-only stats copyable
        let mut blocked_in = input.clone();
        blocked_in.blocked = true;
        let blocked_rows = build_head_ctx_menu_rows(&blocked_in);
        assert!(!find_row(&blocked_rows, CtxAct::InsertRows).unwrap().enabled);
        assert!(!find_row(&blocked_rows, CtxAct::InsertRowsBelow).unwrap().enabled);
        assert!(!find_row(&blocked_rows, CtxAct::HeadStatFormula(HeadStatTarget::InsertSummaryRowBelow, HeadStatFunc::Sum)).unwrap().enabled);
        assert!(find_row(&blocked_rows, CtxAct::HeadCopyStat { is_col: false, bit: 8 }).unwrap().enabled);
        let stats_parent = blocked_rows.iter().find(|r| r.label == "行统计").unwrap();
        assert!(stats_parent.enabled, "stats submenu stays openable in read-only/blocked mode");

        // 5) run_ctx_menu_action dispatches directional, multi-interval, freeze, outline, sort, and stat ops
        let ctx = egui::Context::default();
        let mut host = MockCtxHost::new(); // sel = (1,2)..(3,4)
        run_ctx_menu_action(&mut host, CtxAct::InsertRowsBelow, 1, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::Structural(sheetcore::structural::Structural::InsertRows { at: 4, n: 3 }))
        );
        run_ctx_menu_action(&mut host, CtxAct::InsertRowsBelowCount(5), 1, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::Structural(sheetcore::structural::Structural::InsertRows { at: 4, n: 5 }))
        );
        run_ctx_menu_action(&mut host, CtxAct::InsertColsRight, 2, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::Structural(sheetcore::structural::Structural::InsertCols { at: 5, n: 3 }))
        );
        run_ctx_menu_action(&mut host, CtxAct::InsertColsRightCount(4), 2, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::Structural(sheetcore::structural::Structural::InsertCols { at: 5, n: 4 }))
        );
        run_ctx_menu_action(&mut host, CtxAct::FreezeToRow, 2, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::FreezeToAxis { is_col: false, idx: 2 }));
        run_ctx_menu_action(&mut host, CtxAct::FreezeToCol, 3, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::FreezeToAxis { is_col: true, idx: 3 }));
        run_ctx_menu_action(&mut host, CtxAct::UnfreezePanes, 0, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::UnfreezePanes));
        run_ctx_menu_action(&mut host, CtxAct::HeadSortAsc, 4, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::RequestSort { col: 4, asc: true }));
        run_ctx_menu_action(&mut host, CtxAct::HeadCopyStat { is_col: false, bit: 8 }, 0, &ctx);
        assert_eq!(host.ops.last(), Some(&CtxHostOp::HeadCopyStat { is_col: false, bit: 8 }));
        run_ctx_menu_action(
            &mut host,
            CtxAct::HeadStatFormula(HeadStatTarget::InsertSummaryRowBelow, HeadStatFunc::Average),
            0,
            &ctx,
        );
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::HeadStatFormula {
                target: HeadStatTarget::InsertSummaryRowBelow,
                func: HeadStatFunc::Average,
            })
        );

        // Multi-interval dispatch with Ctrl disjoint selection
        host.extra_rects = vec![(7, 8, 8, 9)];
        run_ctx_menu_action(&mut host, CtxAct::InsertRowsBelow, 1, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::InsertAxisMulti {
                is_col: false,
                after: true,
                count: None,
            })
        );
        run_ctx_menu_action(&mut host, CtxAct::DeleteCols, 2, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::DeleteAxisIntervals {
                is_col: true,
                intervals: vec![(2, 4), (8, 9)],
            })
        );
        run_ctx_menu_action(&mut host, CtxAct::HideRows, 1, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::SetAxisHiddenIntervals {
                is_col: false,
                intervals: vec![(1, 3), (7, 8)],
                hidden: true,
            })
        );
        run_ctx_menu_action(&mut host, CtxAct::InsertInterleavedRows, 1, &ctx);
        assert_eq!(
            host.ops.last(),
            Some(&CtxHostOp::InsertInterleavedAxis { is_col: false })
        );
    }

    #[test]
    fn h12_protected_sheet_ctx_menu_allows_filter_and_sort_via_explicit_caps() {
        // Cell menu on locked cells (`blocked = true`) with AutoFilter + Sort permitted.
        let mut cell_in = default_cell_input();
        cell_in.blocked = true;
        cell_in.has_filter = true;
        cell_in.filter_has_criteria = true;
        cell_in.can_filter = true;
        cell_in.can_sort = true;
        cell_in.paste_ok = false;
        cell_in.merge_ok = false;
        let cell_rows = build_cell_ctx_menu_rows(&cell_in, None);
        assert!(!find_row(&cell_rows, CtxAct::Cut).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::SortAsc).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::SortDesc).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::SortCustom).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::FilterByCellValue).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::FilterByCellFillColor).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::FilterByCellFontColor).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::ClearFilter).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::ReapplyFilter).unwrap().enabled);
        assert!(find_row(&cell_rows, CtxAct::DisableFilter).unwrap().enabled);

        // When `can_filter = false` / `can_sort = false`, those entries are disabled even if unlocked.
        let mut denied_cell = default_cell_input();
        denied_cell.blocked = false;
        denied_cell.has_filter = true;
        denied_cell.filter_has_criteria = true;
        denied_cell.can_filter = false;
        denied_cell.can_sort = false;
        let denied_cell_rows = build_cell_ctx_menu_rows(&denied_cell, None);
        assert!(!find_row(&denied_cell_rows, CtxAct::SortAsc).unwrap().enabled);
        assert!(!find_row(&denied_cell_rows, CtxAct::SortCustom).unwrap().enabled);
        assert!(!find_row(&denied_cell_rows, CtxAct::FilterByCellValue).unwrap().enabled);
        assert!(!find_row(&denied_cell_rows, CtxAct::ClearFilter).unwrap().enabled);
        assert!(!find_row(&denied_cell_rows, CtxAct::DisableFilter).unwrap().enabled);

        // Column header menu on locked cells (`blocked = true`) with AutoFilter + Sort permitted.
        let mut head_in = HeadCtxMenuInput::default_for(true);
        head_in.blocked = true;
        head_in.paste_ok = false;
        head_in.can_hide = false;
        head_in.has_filter = true;
        head_in.filter_has_criteria = true;
        head_in.can_filter = true;
        head_in.can_sort = true;
        let head_rows = build_head_ctx_menu_rows(&head_in);
        assert!(!find_row(&head_rows, CtxAct::Cut).unwrap().enabled);
        assert!(find_row(&head_rows, CtxAct::HeadSortAsc).unwrap().enabled);
        assert!(find_row(&head_rows, CtxAct::HeadSortDesc).unwrap().enabled);
        assert!(find_row(&head_rows, CtxAct::SortCustom).unwrap().enabled);
        assert!(find_row(&head_rows, CtxAct::ClearFilter).unwrap().enabled);
        assert!(find_row(&head_rows, CtxAct::ReapplyFilter).unwrap().enabled);
        assert!(find_row(&head_rows, CtxAct::DisableFilter).unwrap().enabled);

        head_in.can_filter = false;
        head_in.can_sort = false;
        let denied_head_rows = build_head_ctx_menu_rows(&head_in);
        assert!(!find_row(&denied_head_rows, CtxAct::HeadSortAsc).unwrap().enabled);
        assert!(!find_row(&denied_head_rows, CtxAct::ClearFilter).unwrap().enabled);
        assert!(!find_row(&denied_head_rows, CtxAct::DisableFilter).unwrap().enabled);
    }
}

#[cfg(test)]
mod m5p2c_n590;
