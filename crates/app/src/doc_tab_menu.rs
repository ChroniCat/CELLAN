//! WPS 风格顶部文档标签页与标签栏空白区右键菜单（零 `SheetApp` 耦合）。
//!
//! 本模块负责纯数据结构、菜单条目与动态灰态构建、键盘导航（↑/↓/←/→/Home/End/Enter/Esc）、
//! 对角线子菜单宽限、高对比/深色/护眼/浅色四主题视觉渲染及 AccessKit 语义标注；
//! 所有文档/标签变更均回传 `DocTabMenuAction` 交由既有宿主入口（`doc_io` / `SheetApp`）执行。

use std::borrow::Cow;

use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, Sense, Stroke, Vec2};

use crate::i18n::{is_en, pick};
use crate::theme;
use crate::tokens;
use crate::ui_icons::{self, Icon};
use crate::ui_kit;

const MENU_ROW_H: f32 = 25.0;
const MENU_SEP_H: f32 = 7.0;
const MENU_PAD_V: f32 = 8.0;
const SUBMENU_GRACE_SECS: f64 = 0.16;
const SUBMENU_GRACE_MAX_SECS: f64 = 0.45;

/// 顶部标签栏右键菜单归属目标。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DocTabMenuTarget {
    /// 右键点中某个具体工作簿标签页（按稳定 `doc_uid` 绑定）
    Tab(u64),
    /// 右键点中顶部标签栏空白区域
    Strip,
}

/// 顶部文档标签右键菜单运行时状态（存入 `AppWorkspaceState`）。
#[derive(Clone, Debug)]
pub(crate) struct DocTabMenuState {
    pub(crate) target: DocTabMenuTarget,
    pub(crate) pos: Pos2,
    pub(crate) opened_pass: u64,
    pub(crate) key: usize,
    pub(crate) sub: Option<usize>,
    pub(crate) sub_key: usize,
}

impl DocTabMenuState {
    pub(crate) fn for_tab(uid: u64, pos: Pos2, opened_pass: u64) -> Self {
        Self {
            target: DocTabMenuTarget::Tab(uid),
            pos,
            opened_pass,
            key: 0,
            sub: None,
            sub_key: 0,
        }
    }

    pub(crate) fn for_strip(pos: Pos2, opened_pass: u64) -> Self {
        Self {
            target: DocTabMenuTarget::Strip,
            pos,
            opened_pass,
            key: 0,
            sub: None,
            sub_key: 0,
        }
    }
}

/// 顶部文档标签右键菜单动作（全部映射到真实能力，零空壳项）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DocTabMenuAction {
    // 创建、固定与重命名
    NewBlankTab,
    OpenFile,
    TogglePinTab,
    RenameTab,
    // 保存与重载
    SaveTab,
    SaveAsTab,
    SaveAllTabs,
    ReloadFromDisk,
    // 位置与复制
    RevealInExplorer,
    CopyFilePath,
    CopyFileName,
    CopyFolderPath,
    // 窗口与视图
    OpenInIndependentWindow,
    CompareSideBySide,
    SpawnNewWindow,
    // 共享、备份与安全
    ShareCollab,
    OpenBackupCenter,
    BackupNow,
    OpenVersionHistory,
    EncryptWorkbook,
    ProtectSheet,
    OpenAuditLog,
    // 导出、打印与文档信息
    PrintPreview,
    ExportPdf,
    ExportCleanCopy,
    ExportCsv,
    WorkbookInfo,
    // 关闭与恢复
    CloseTab,
    CloseOtherTabs,
    CloseTabsToLeft,
    CloseTabsToRight,
    CloseAllTabs,
    ReopenClosedTab,
}

/// 菜单渲染前由宿主构造的只读状态快照（O(tabs)，零单元格遍历与磁盘 I/O）。
#[derive(Clone, Debug, Default)]
pub(crate) struct DocTabMenuSnapshot {
    pub(crate) pinned: bool,
    pub(crate) has_path: bool,
    pub(crate) has_unsaved_changes: bool,
    pub(crate) saving: bool,
    pub(crate) loading: bool,
    pub(crate) csv_exporting: bool,
    pub(crate) collaborating: bool,
    pub(crate) rename_disabled_reason: Option<String>,
    pub(crate) any_dirty_saveable: bool,
    pub(crate) closeable_other_count: usize,
    pub(crate) closeable_left_count: usize,
    pub(crate) closeable_right_count: usize,
    pub(crate) closeable_all_count: usize,
    pub(crate) can_reopen_closed: bool,
    pub(crate) has_resign: bool,
}

/// 单行菜单定义（支持主项、分隔线、勾选态、级联子菜单与禁用原因提示）。
#[derive(Clone, Debug)]
pub(crate) struct DocTabMenuRow {
    pub(crate) label: Cow<'static, str>,
    pub(crate) icon: Option<Icon>,
    pub(crate) shortcut: &'static str,
    pub(crate) act: Option<DocTabMenuAction>,
    pub(crate) children: Vec<DocTabMenuRow>,
    pub(crate) enabled: bool,
    pub(crate) checked: bool,
    pub(crate) disabled_reason: Option<Cow<'static, str>>,
}

impl DocTabMenuRow {
    fn item(
        label: impl Into<Cow<'static, str>>,
        icon: Option<Icon>,
        shortcut: &'static str,
        act: DocTabMenuAction,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            shortcut,
            act: Some(act),
            children: Vec::new(),
            enabled: true,
            checked: false,
            disabled_reason: None,
        }
    }

    fn parent(
        label: impl Into<Cow<'static, str>>,
        icon: Option<Icon>,
        children: Vec<DocTabMenuRow>,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            shortcut: "",
            act: None,
            children,
            enabled: true,
            checked: false,
            disabled_reason: None,
        }
    }

    fn sep() -> Self {
        Self {
            label: Cow::Borrowed(""),
            icon: None,
            shortcut: "",
            act: None,
            children: Vec::new(),
            enabled: false,
            checked: false,
            disabled_reason: None,
        }
    }

    fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    fn with_checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    fn with_disabled_reason(mut self, reason: Option<Cow<'static, str>>) -> Self {
        if !self.enabled {
            self.disabled_reason = reason;
        }
        self
    }

    pub(crate) fn is_sep(&self) -> bool {
        self.label.is_empty()
    }

    pub(crate) fn is_focusable(&self) -> bool {
        !self.is_sep() && self.enabled
    }
}

/// 构建针对某个具体顶部文档标签页的 WPS 完整右键菜单。
pub(crate) fn build_doc_tab_menu_rows(snap: &DocTabMenuSnapshot) -> Vec<DocTabMenuRow> {
    let p = pick;
    let io_busy = snap.saving || snap.loading;
    let can_rename = snap.rename_disabled_reason.is_none();
    let can_reload = snap.has_path
        && !snap.has_unsaved_changes
        && !snap.collaborating
        && !io_busy
        && !snap.csv_exporting;
    let reload_reason = if !snap.has_path {
        Some(Cow::Borrowed(p(
            "未保存的工作簿尚无磁盘文件",
            "Unsaved workbook has no file on disk",
        )))
    } else if snap.has_unsaved_changes {
        Some(Cow::Borrowed(p(
            "当前有未保存修改，请先保存或关闭后再重新加载",
            "Save or discard unsaved changes before reloading from disk",
        )))
    } else if snap.collaborating {
        Some(Cow::Borrowed(p(
            "协作中的工作簿暂不支持从磁盘重新加载",
            "Cannot reload from disk while collaborating",
        )))
    } else if io_busy || snap.csv_exporting {
        Some(Cow::Borrowed(p(
            "当前正在执行文件读写任务",
            "File I/O is currently in progress",
        )))
    } else {
        None
    };
    let no_path_reason = Some(Cow::Borrowed(p(
        "此工作簿尚未保存到本地磁盘",
        "This workbook has not been saved to disk yet",
    )));

    let save_label = if snap.has_resign {
        p("保存并重新签名…", "Save & Re-sign…")
    } else {
        p("保存", "Save")
    };

    let share_protect_children = vec![
        DocTabMenuRow::item(
            p("局域网协作 / 成员管理…", "Share / LAN Collaborate…"),
            Some(Icon::Share),
            "",
            DocTabMenuAction::ShareCollab,
        )
        .with_enabled(!snap.loading),
        DocTabMenuRow::item(
            p("本地备份中心…", "Backup Center…"),
            Some(Icon::Revision),
            "",
            DocTabMenuAction::OpenBackupCenter,
        ),
        DocTabMenuRow::item(
            p("立即备份", "Back Up Now"),
            Some(Icon::Save),
            "",
            DocTabMenuAction::BackupNow,
        )
        .with_enabled(!io_busy && !snap.csv_exporting),
        DocTabMenuRow::item(
            p("版本历史…", "Version History…"),
            Some(Icon::ShowChanges),
            "",
            DocTabMenuAction::OpenVersionHistory,
        )
        .with_enabled(snap.has_path && !snap.loading)
        .with_disabled_reason(if !snap.has_path {
            no_path_reason.clone()
        } else {
            None
        }),
        DocTabMenuRow::sep(),
        DocTabMenuRow::item(
            p("加密文档…", "Encrypt Workbook…"),
            Some(Icon::Lock),
            "",
            DocTabMenuAction::EncryptWorkbook,
        )
        .with_enabled(!snap.loading),
        DocTabMenuRow::item(
            p("保护工作表…", "Protect Sheet…"),
            Some(Icon::Lock),
            "",
            DocTabMenuAction::ProtectSheet,
        )
        .with_enabled(!snap.loading),
        DocTabMenuRow::item(
            p("编辑审计记录…", "Edit Audit Log…"),
            Some(Icon::Revision),
            "",
            DocTabMenuAction::OpenAuditLog,
        )
        .with_enabled(!snap.loading),
    ];

    let export_more_children = vec![
        DocTabMenuRow::item(
            p("打印 / 打印预览", "Print / Preview"),
            Some(Icon::Print),
            "Ctrl+P",
            DocTabMenuAction::PrintPreview,
        )
        .with_enabled(!snap.loading),
        DocTabMenuRow::item(
            p("导出为 PDF…", "Export as PDF…"),
            Some(Icon::PdfExport),
            "",
            DocTabMenuAction::ExportPdf,
        )
        .with_enabled(!snap.loading),
        DocTabMenuRow::item(
            p(
                "导出对外副本（无审计记录）(.xlsx)…",
                "Export Clean Copy (No Audit) (.xlsx)…",
            ),
            Some(Icon::SaveAs),
            "",
            DocTabMenuAction::ExportCleanCopy,
        )
        .with_enabled(!snap.loading),
        DocTabMenuRow::item(
            p("导出为 CSV / 文本…", "Export CSV / Text…"),
            Some(Icon::ImportCsv),
            "",
            DocTabMenuAction::ExportCsv,
        )
        .with_enabled(!snap.loading && !snap.csv_exporting),
        DocTabMenuRow::sep(),
        DocTabMenuRow::item(
            p("复制所在文件夹路径", "Copy Folder Path"),
            Some(Icon::Copy),
            "",
            DocTabMenuAction::CopyFolderPath,
        )
        .with_enabled(snap.has_path)
        .with_disabled_reason(no_path_reason.clone()),
        DocTabMenuRow::item(
            p("并排比较…", "Compare Side by Side…"),
            Some(Icon::Compare),
            "",
            DocTabMenuAction::CompareSideBySide,
        )
        .with_enabled(!snap.loading),
        DocTabMenuRow::item(
            p("新建独立主窗口", "New Application Window"),
            Some(Icon::AppAdd),
            "",
            DocTabMenuAction::SpawnNewWindow,
        ),
        DocTabMenuRow::item(
            p("文档信息与属性…", "Workbook Info & Properties…"),
            Some(Icon::About),
            "",
            DocTabMenuAction::WorkbookInfo,
        )
        .with_enabled(!snap.loading),
    ];

    let pin_label = if snap.pinned {
        p("取消固定标签页", "Unpin Tab")
    } else {
        p("固定标签页", "Pin Tab")
    };

    vec![
        DocTabMenuRow::item(
            p("新建空白标签页", "New Blank Tab"),
            Some(Icon::NewFile),
            "Ctrl+N",
            DocTabMenuAction::NewBlankTab,
        ),
        DocTabMenuRow::item(pin_label, Some(Icon::Pin), "", DocTabMenuAction::TogglePinTab)
            .with_checked(snap.pinned),
        DocTabMenuRow::item(
            p("重命名", "Rename"),
            Some(Icon::NameTag),
            "",
            DocTabMenuAction::RenameTab,
        )
        .with_enabled(can_rename)
        .with_disabled_reason(snap.rename_disabled_reason.clone().map(Cow::Owned)),
        DocTabMenuRow::sep(),
        DocTabMenuRow::item(save_label, Some(Icon::Save), "Ctrl+S", DocTabMenuAction::SaveTab)
            .with_enabled(!io_busy),
        DocTabMenuRow::item(
            p("另存为…", "Save As…"),
            Some(Icon::SaveAs),
            "F12",
            DocTabMenuAction::SaveAsTab,
        )
        .with_enabled(!io_busy),
        DocTabMenuRow::item(
            p("全部保存", "Save All"),
            Some(Icon::Save),
            "",
            DocTabMenuAction::SaveAllTabs,
        )
        .with_enabled(snap.any_dirty_saveable),
        DocTabMenuRow::item(
            p("从磁盘重新加载", "Reload from Disk"),
            Some(Icon::Refresh),
            "",
            DocTabMenuAction::ReloadFromDisk,
        )
        .with_enabled(can_reload)
        .with_disabled_reason(reload_reason),
        DocTabMenuRow::sep(),
        DocTabMenuRow::item(
            p("打开文件所在文件夹", "Open Containing Folder"),
            Some(Icon::FolderPlus),
            "",
            DocTabMenuAction::RevealInExplorer,
        )
        .with_enabled(snap.has_path)
        .with_disabled_reason(no_path_reason.clone()),
        DocTabMenuRow::item(
            p("复制文件路径", "Copy File Path"),
            Some(Icon::Copy),
            "",
            DocTabMenuAction::CopyFilePath,
        )
        .with_enabled(snap.has_path)
        .with_disabled_reason(no_path_reason),
        DocTabMenuRow::item(
            p("复制文件名", "Copy File Name"),
            Some(Icon::Copy),
            "",
            DocTabMenuAction::CopyFileName,
        ),
        DocTabMenuRow::sep(),
        DocTabMenuRow::item(
            p("在独立窗口中打开", "Open in New Window"),
            Some(Icon::NewView),
            "",
            DocTabMenuAction::OpenInIndependentWindow,
        )
        .with_enabled(!snap.loading),
        DocTabMenuRow::parent(
            p("共享与保护", "Share & Protect"),
            Some(Icon::Share),
            share_protect_children,
        ),
        DocTabMenuRow::parent(
            p("导出与更多", "Export & More"),
            Some(Icon::Print),
            export_more_children,
        ),
        DocTabMenuRow::sep(),
        DocTabMenuRow::item(
            p("关闭标签页", "Close Tab"),
            Some(Icon::Close),
            "Ctrl+W",
            DocTabMenuAction::CloseTab,
        )
        .with_enabled(!snap.csv_exporting),
        DocTabMenuRow::item(
            p("关闭其他标签页", "Close Other Tabs"),
            None,
            "",
            DocTabMenuAction::CloseOtherTabs,
        )
        .with_enabled(snap.closeable_other_count > 0),
        DocTabMenuRow::item(
            p("关闭左侧标签页", "Close Tabs to the Left"),
            None,
            "",
            DocTabMenuAction::CloseTabsToLeft,
        )
        .with_enabled(snap.closeable_left_count > 0),
        DocTabMenuRow::item(
            p("关闭右侧标签页", "Close Tabs to the Right"),
            None,
            "",
            DocTabMenuAction::CloseTabsToRight,
        )
        .with_enabled(snap.closeable_right_count > 0),
        DocTabMenuRow::item(
            p("关闭全部标签页", "Close All Tabs"),
            None,
            "",
            DocTabMenuAction::CloseAllTabs,
        )
        .with_enabled(snap.closeable_all_count > 0),
        DocTabMenuRow::item(
            p("重新打开关闭的标签页", "Reopen Closed Tab"),
            Some(Icon::Undo),
            "Ctrl+Shift+T",
            DocTabMenuAction::ReopenClosedTab,
        )
        .with_enabled(snap.can_reopen_closed),
    ]
}

/// 构建顶部标签栏空白区域右键菜单。
pub(crate) fn build_doc_tab_strip_menu_rows(snap: &DocTabMenuSnapshot) -> Vec<DocTabMenuRow> {
    let p = pick;
    vec![
        DocTabMenuRow::item(
            p("新建空白标签页", "New Blank Tab"),
            Some(Icon::NewFile),
            "Ctrl+N",
            DocTabMenuAction::NewBlankTab,
        ),
        DocTabMenuRow::item(
            p("打开文件…", "Open File…"),
            Some(Icon::Open),
            "Ctrl+O",
            DocTabMenuAction::OpenFile,
        ),
        DocTabMenuRow::item(
            p("重新打开关闭的标签页", "Reopen Closed Tab"),
            Some(Icon::Undo),
            "Ctrl+Shift+T",
            DocTabMenuAction::ReopenClosedTab,
        )
        .with_enabled(snap.can_reopen_closed),
        DocTabMenuRow::sep(),
        DocTabMenuRow::item(
            p("全部保存", "Save All"),
            Some(Icon::Save),
            "",
            DocTabMenuAction::SaveAllTabs,
        )
        .with_enabled(snap.any_dirty_saveable),
        DocTabMenuRow::item(
            p("关闭全部标签页", "Close All Tabs"),
            Some(Icon::Close),
            "",
            DocTabMenuAction::CloseAllTabs,
        )
        .with_enabled(snap.closeable_all_count > 0),
        DocTabMenuRow::sep(),
        DocTabMenuRow::item(
            p("新建独立主窗口", "New Application Window"),
            Some(Icon::AppAdd),
            "",
            DocTabMenuAction::SpawnNewWindow,
        ),
    ]
}

pub(crate) fn menu_height(rows: &[DocTabMenuRow]) -> f32 {
    let body: f32 = rows
        .iter()
        .map(|r| if r.is_sep() { MENU_SEP_H } else { MENU_ROW_H })
        .sum();
    body + MENU_PAD_V
}

fn next_focusable(rows: &[DocTabMenuRow], from: usize, dir: isize) -> Option<usize> {
    let len = rows.len();
    if len == 0 {
        return None;
    }
    let mut cur = from.min(len - 1) as isize;
    for _ in 0..len {
        cur = (cur + dir).rem_euclid(len as isize);
        let idx = cur as usize;
        if rows[idx].is_focusable() {
            return Some(idx);
        }
    }
    None
}

fn first_focusable(rows: &[DocTabMenuRow]) -> usize {
    next_focusable(rows, rows.len().saturating_sub(1), 1).unwrap_or(0)
}

fn bounded_panel(anchor: Pos2, size: Vec2, bounds: Rect) -> Rect {
    let clamped_size = size.min(bounds.size());
    Rect::from_min_size(anchor.clamp(bounds.min, bounds.max - clamped_size), clamped_size)
}

fn opens_left(parent: Rect, bounds: Rect, width: f32) -> bool {
    let right = bounds.right() - parent.right();
    right < width && parent.left() - bounds.left() > right
}

#[derive(Clone, Copy, Debug)]
struct SubmenuGrace {
    opened: u64,
    row: usize,
    started: f64,
    last_move: f64,
}

fn moving_toward_submenu(delta: Vec2, pos: Option<Pos2>, sub_rect: Option<Rect>) -> bool {
    let (Some(pos), Some(sub)) = (pos, sub_rect) else {
        return false;
    };
    if delta.x.abs() < 0.25 {
        return false;
    }
    if sub.left() >= pos.x {
        delta.x > 0.0
    } else if sub.right() <= pos.x {
        delta.x < 0.0
    } else {
        false
    }
}

#[derive(Default)]
struct PanelResult {
    rows: Vec<Rect>,
    pointed: Option<usize>,
    clicked: Option<usize>,
}

fn render_panel(
    ctx: &egui::Context,
    id: egui::Id,
    rect: Rect,
    opened: u64,
    rows: &[DocTabMenuRow],
    selected: Option<usize>,
    open_child: Option<usize>,
    reveal: bool,
) -> PanelResult {
    let mut result = PanelResult::default();
    let pal = theme::palette();
    let first_layout_pass = ctx.memory(|m| m.area_rect(id)).is_none();
    let enter = ui_kit::anim_enter(ctx, id.with(opened));
    let draw_pos = rect.min + Vec2::new(0.0, (1.0 - enter) * 3.0);
    egui::Area::new(id)
        .order(egui::Order::Foreground)
        .movable(false)
        .constrain(false)
        .fade_in(false)
        .fixed_pos(draw_pos)
        .default_size(rect.size())
        .show(ctx, |ui| {
            let (panel_rect, _) = ui.allocate_exact_size(rect.size(), Sense::hover());
            let frame = ui_kit::popup_frame(ui.style()).inner_margin(0);
            ui.painter()
                .add(frame.paint(panel_rect.shrink(frame.stroke.width)));
            let inner = panel_rect.shrink2(Vec2::new(1.0, MENU_PAD_V * 0.5));
            let mut body = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(inner)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            body.spacing_mut().item_spacing = Vec2::ZERO;
            ui_kit::style_list_scrollbar(&mut body);
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt(id.with("scroll"))
                .max_height(inner.height())
                .min_scrolled_height(inner.height())
                .auto_shrink([false, false]);
            let session_id = id.with("scroll_session");
            let fresh = ctx.data_mut(|d| {
                let fresh = d.get_temp::<u64>(session_id) != Some(opened);
                if fresh {
                    d.insert_temp(session_id, opened);
                }
                fresh
            });
            if fresh {
                scroll = scroll.vertical_scroll_offset(0.0);
            }
            scroll.show(&mut body, |ui| {
                // The first pointer event has zero delta. Remember its position per menu session.
                let pos = ui.input(|i| i.pointer.hover_pos());
                let pointer_moved = ui.ctx().data_mut(|d| {
                    let key = id.with("last_pos");
                    let prev = d.get_temp::<(u64, Option<Pos2>)>(key);
                    d.insert_temp(key, (opened, pos));
                    pos.is_some() && prev != Some((opened, pos))
                });
                for (idx, row) in rows.iter().enumerate() {
                    let h = if row.is_sep() { MENU_SEP_H } else { MENU_ROW_H };
                    let (row_id, r) = ui.allocate_space(Vec2::new(ui.available_width(), h));
                    result.rows.push(r);
                    if reveal && selected == Some(idx) {
                        ui.scroll_to_rect(r, None);
                    }
                    if row.is_sep() {
                        ui.painter().line_segment(
                            [
                                Pos2::new(r.left() + 8.0, r.center().y),
                                Pos2::new(r.right() - 8.0, r.center().y),
                            ],
                            Stroke::new(1.0_f32, pal.card_border),
                        );
                        continue;
                    }
                    let sense = if row.enabled {
                        Sense::click()
                    } else {
                        Sense::hover()
                    };
                    let resp = ui.interact(r, row_id, sense);
                    let active = row.enabled && (selected == Some(idx) || open_child == Some(idx));
                    if row.enabled && resp.hovered() && pointer_moved {
                        result.pointed = Some(idx);
                    }
                    if row.enabled && resp.clicked() {
                        result.clicked = Some(idx);
                    }
                    let hov_t = ui_kit::anim_hover(
                        ctx,
                        row_id.with("hov"),
                        row.enabled && (active || (pointer_moved && resp.hovered())),
                    );
                    let bg_rect = r.shrink2(Vec2::new(4.0, 1.0));
                    let bg = if row.enabled && resp.is_pointer_button_down_on() {
                        pal.pressed
                    } else {
                        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
                    };
                    if bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(
                            bg_rect,
                            f32::from(tokens::surface::CONTROL_R),
                            bg,
                        );
                    }
                    if active && pal.theme == theme::AppTheme::HighContrast {
                        ui.painter().rect_stroke(
                            bg_rect,
                            f32::from(tokens::surface::CONTROL_R),
                            Stroke::new(1.0_f32, pal.accent),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let text_col = if row.enabled { pal.text } else { pal.text_muted };
                    let weak_col = if row.enabled {
                        pal.text_weak
                    } else {
                        pal.text_muted
                    };
                    if let Some(icon) = row.icon {
                        let icon_col = if row.enabled && row.checked {
                            pal.accent
                        } else if row.enabled {
                            pal.text
                        } else {
                            pal.text_muted
                        };
                        ui_icons::draw_mono(
                            ui.painter(),
                            Rect::from_center_size(
                                Pos2::new(r.left() + 18.0, r.center().y),
                                Vec2::splat(14.0),
                            ),
                            icon,
                            icon_col,
                        );
                    }
                    let right_pad = if !row.shortcut.is_empty() {
                        let sc = ui.painter().layout_no_wrap(
                            row.shortcut.to_owned(),
                            FontId::proportional(11.0),
                            weak_col,
                        );
                        let w = sc.size().x + 16.0;
                        let spos = Align2::RIGHT_CENTER
                            .anchor_size(Pos2::new(r.right() - 12.0, r.center().y), sc.size())
                            .min;
                        ui.painter().galley(spos, sc, weak_col);
                        w
                    } else if !row.children.is_empty() {
                        ui_kit::caret_right(
                            ui,
                            Pos2::new(r.right() - 12.0, r.center().y),
                            weak_col,
                        );
                        22.0
                    } else {
                        12.0
                    };
                    let text_left = r.left() + 34.0;
                    let max_w = (r.right() - right_pad - text_left).max(20.0);
                    let mut job = egui::text::LayoutJob::simple_singleline(
                        row.label.as_ref().to_owned(),
                        FontId::proportional(ui_kit::T_BODY),
                        text_col,
                    );
                    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
                    let galley = ui.painter().layout_job(job);
                    let elided = galley.elided;
                    let tpos = Align2::LEFT_CENTER
                        .anchor_size(Pos2::new(text_left, r.center().y), galley.size())
                        .min;
                    ui.painter_at(r).galley(tpos, galley, text_col);
                    ui_kit::focus_ring(
                        ui,
                        &resp,
                        bg_rect,
                        f32::from(tokens::surface::CONTROL_R),
                    );
                    let _ = ctx.accesskit_node_builder(resp.id, |node| {
                        node.set_role(egui::accesskit::Role::MenuItem);
                        node.set_label(row.label.as_ref().to_owned());
                        if !row.enabled {
                            node.set_disabled();
                        }
                        if !row.children.is_empty() {
                            node.set_has_popup(egui::accesskit::HasPopup::Menu);
                        }
                        if row.checked {
                            node.set_selected(true);
                        }
                    });
                    if !row.enabled {
                        if let Some(reason) = row.disabled_reason.as_deref() {
                            let _ = resp.on_hover_text(reason);
                        }
                    } else if elided {
                        let _ = resp.on_hover_text(row.label.as_ref());
                    }
                }
            });
        });
    if first_layout_pass {
        ctx.request_discard("doc_tab_menu_area_init");
    }
    result
}

/// 渲染顶部文档标签右键菜单；若用户选中某项或取消关闭，自动更新 `menu_slot` 并返回待执行动作与菜单矩形（供底层网格点击拦截）。
pub(crate) fn show_doc_tab_context_menu(
    ctx: &egui::Context,
    menu_slot: &mut Option<DocTabMenuState>,
    snap: &DocTabMenuSnapshot,
) -> (Option<(DocTabMenuTarget, DocTabMenuAction)>, Vec<Rect>) {
    let id = egui::Id::new("wps_doc_tab_context_menu");
    let dismiss_pass_id = id.with("dismiss_pass");
    let session_id = id.with("menu_opened");
    let engaged_id = id.with("engaged");
    let grace_id = id.with("sub_grace");
    let last_sub_id = id.with("last_sub_rect");
    let clear_temp = |ctx: &egui::Context| {
        ui_kit::clear_popup_dismiss_pass(ctx, dismiss_pass_id);
        ctx.data_mut(|d| {
            d.remove_temp::<u64>(session_id);
            d.remove_temp::<(u64, bool)>(engaged_id);
            d.insert_temp::<Option<SubmenuGrace>>(grace_id, None);
            d.insert_temp::<Option<(u64, usize, Rect)>>(last_sub_id, None);
        });
    };

    let Some(state) = menu_slot.as_ref() else {
        clear_temp(ctx);
        return (None, Vec::new());
    };
    let (target, anchor, opened) = (state.target, state.pos, state.opened_pass);
    let (mut key, mut child, mut sub_key) = (state.key, state.sub, state.sub_key);

    let prev_opened = ctx.data(|d| d.get_temp::<u64>(session_id));
    if prev_opened != Some(opened) {
        ui_kit::clear_popup_dismiss_pass(ctx, dismiss_pass_id);
        ctx.data_mut(|d| {
            d.insert_temp(session_id, opened);
            d.remove_temp::<(u64, bool)>(engaged_id);
            d.insert_temp::<Option<SubmenuGrace>>(grace_id, None);
            d.insert_temp::<Option<(u64, usize, Rect)>>(last_sub_id, None);
        });
    }

    let rows = match target {
        DocTabMenuTarget::Tab(_) => build_doc_tab_menu_rows(snap),
        DocTabMenuTarget::Strip => build_doc_tab_strip_menu_rows(snap),
    };
    child = child.filter(|&i| {
        rows.get(i)
            .is_some_and(|r| r.enabled && !r.children.is_empty())
    });
    if !rows.get(key).is_some_and(DocTabMenuRow::is_focusable) {
        key = first_focusable(&rows);
    }

    let en = is_en();
    let root_w = if en { 268.0 } else { 248.0 };
    let sub_w = if en { 258.0 } else { 236.0 };
    let bounds = ctx.screen_rect().shrink(4.0);
    let parent = bounded_panel(anchor, Vec2::new(root_w, menu_height(&rows)), bounds);
    let child_opens_left = |row_idx: usize| -> bool {
        rows.get(row_idx)
            .is_some_and(|r| !r.children.is_empty() && opens_left(parent, bounds, sub_w))
    };

    let pressed = ctx.input_mut(|i| {
        [
            Key::Escape,
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::Home,
            Key::End,
            Key::Enter,
        ]
        .into_iter()
        .find(|k| i.consume_key(egui::Modifiers::NONE, *k))
    });

    let mut action: Option<DocTabMenuAction> = None;
    let reveal_child = pressed.is_some();
    let reveal_parent = child.is_none() && pressed.is_some();
    match pressed {
        Some(Key::Escape) if child.is_none() => {
            *menu_slot = None;
            clear_temp(ctx);
            ctx.request_repaint();
            return (None, Vec::new());
        }
        Some(Key::Escape) => child = None,
        Some(Key::ArrowLeft) => {
            if let Some(i) = child {
                if !child_opens_left(i) {
                    child = None;
                }
            } else if let Some(row) = rows
                .get(key)
                .filter(|r| r.enabled && !r.children.is_empty())
                && child_opens_left(key)
            {
                child = Some(key);
                sub_key = first_focusable(&row.children);
            }
        }
        Some(Key::ArrowRight) => {
            if let Some(i) = child {
                if child_opens_left(i) {
                    child = None;
                }
            } else if let Some(row) = rows
                .get(key)
                .filter(|r| r.enabled && !r.children.is_empty())
            {
                child = Some(key);
                sub_key = first_focusable(&row.children);
            }
        }
        Some(k @ (Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End)) => {
            let (items, selected) = if let Some(i) = child {
                (&rows[i].children[..], &mut sub_key)
            } else {
                (&rows[..], &mut key)
            };
            let (from, dir) = match k {
                Key::Home => (items.len().saturating_sub(1), 1),
                Key::End => (0, -1),
                Key::ArrowUp => (*selected, -1),
                _ => (*selected, 1),
            };
            if let Some(next) = next_focusable(items, from, dir) {
                *selected = next;
            }
        }
        Some(Key::Enter) => {
            if let Some(i) = child {
                action = rows[i]
                    .children
                    .get(sub_key)
                    .filter(|r| r.enabled)
                    .and_then(|r| r.act);
            } else if let Some(row) = rows.get(key).filter(|r| r.enabled) {
                if row.act.is_some() {
                    action = row.act;
                } else if !row.children.is_empty() {
                    child = Some(key);
                    sub_key = first_focusable(&row.children);
                }
            }
        }
        _ => {}
    }

    let was_engaged = ctx
        .data(|d| d.get_temp::<(u64, bool)>(engaged_id))
        .is_some_and(|(f, e)| f == opened && e);
    let mut engaged = was_engaged || pressed.is_some() || child.is_some();

    let root = render_panel(
        ctx,
        id,
        parent,
        opened,
        &rows,
        if engaged || child.is_some() {
            Some(child.unwrap_or(key))
        } else {
            None
        },
        child,
        reveal_parent,
    );
    let mut rects = vec![parent];

    let (now, pointer_pos, pointer_delta) =
        ctx.input(|i| (i.time, i.pointer.hover_pos(), i.pointer.delta()));
    let last_sub_rect = ctx
        .data(|d| {
            d.get_temp::<Option<(u64, usize, Rect)>>(last_sub_id)
                .flatten()
        })
        .filter(|(f, si, _)| *f == opened && Some(*si) == child)
        .map(|(_, _, r)| r);
    let mut grace = ctx
        .data(|d| d.get_temp::<Option<SubmenuGrace>>(grace_id).flatten())
        .filter(|g| g.opened == opened);

    let apply_hover = |i: usize, key: &mut usize, child: &mut Option<usize>, sub_key: &mut usize| {
        *key = i;
        let next = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
        if next != *child {
            *child = next;
            *sub_key = next.map_or(0, |n| first_focusable(&rows[n].children));
        }
    };

    if pressed.is_some() {
        grace = None;
    }
    if let Some(i) = root.clicked {
        engaged = true;
        grace = None;
        key = i;
        let next = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
        if next != child {
            child = next;
            sub_key = next.map_or(0, |n| first_focusable(&rows[n].children));
        }
        action = rows[i].act;
    } else if let Some(i) = root.pointed.filter(|_| pressed.is_none()) {
        engaged = true;
        let next_child = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
        if child.is_some() && next_child != child && now > 0.0 {
            let toward = moving_toward_submenu(pointer_delta, pointer_pos, last_sub_rect);
            let mut g = grace.unwrap_or(SubmenuGrace {
                opened,
                row: i,
                started: now,
                last_move: now,
            });
            g.row = i;
            if toward {
                g.last_move = now;
            }
            if now - g.last_move >= SUBMENU_GRACE_SECS || now - g.started >= SUBMENU_GRACE_MAX_SECS
            {
                apply_hover(g.row, &mut key, &mut child, &mut sub_key);
                grace = None;
            } else {
                grace = Some(g);
                ctx.request_repaint_after(std::time::Duration::from_millis(25));
            }
        } else {
            grace = None;
            apply_hover(i, &mut key, &mut child, &mut sub_key);
        }
    } else if let Some(g) = grace.filter(|_| pressed.is_none() && child.is_some()) {
        let in_sub = last_sub_rect.is_some_and(|r| pointer_pos.is_some_and(|p| r.contains(p)));
        if in_sub {
            grace = None;
        } else if pointer_pos.is_some_and(|p| parent.contains(p)) {
            if now - g.last_move >= SUBMENU_GRACE_SECS || now - g.started >= SUBMENU_GRACE_MAX_SECS
            {
                apply_hover(g.row, &mut key, &mut child, &mut sub_key);
                grace = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(25));
            }
        } else {
            grace = None;
        }
    }

    let mut rendered_sub: Option<(usize, Rect)> = None;
    if let Some(i) = child {
        if let Some(row_rect) = root.rows.get(i).copied()
            && row_rect.intersects(parent.shrink2(Vec2::new(0.0, MENU_PAD_V * 0.5)))
        {
            let kids = &rows[i].children;
            if !kids.get(sub_key).is_some_and(DocTabMenuRow::is_focusable) {
                sub_key = first_focusable(kids);
            }
            let x = if opens_left(parent, bounds, sub_w) {
                parent.left() - sub_w
            } else {
                parent.right()
            };
            let panel = bounded_panel(
                Pos2::new(x, row_rect.top() - MENU_PAD_V * 0.5),
                Vec2::new(sub_w, menu_height(kids)),
                bounds,
            );
            let sub_res = render_panel(
                ctx,
                id.with(("sub", i)),
                panel,
                opened,
                kids,
                Some(sub_key),
                None,
                reveal_child,
            );
            rects.push(panel);
            rendered_sub = Some((i, panel));
            if pointer_pos.is_some_and(|p| panel.contains(p))
                || sub_res.pointed.is_some()
                || sub_res.clicked.is_some()
            {
                grace = None;
            }
            if let Some(k) = sub_res.pointed.filter(|_| pressed.is_none()) {
                sub_key = k;
            }
            if let Some(k) = sub_res.clicked {
                action = kids[k].act;
            }
        }
    }

    if let Some(act) = action {
        *menu_slot = None;
        clear_temp(ctx);
        ctx.request_repaint();
        return (Some((target, act)), rects);
    }

    if ui_kit::should_dismiss_popup(ctx, dismiss_pass_id, &rects) {
        *menu_slot = None;
        clear_temp(ctx);
        ctx.request_repaint();
        return (None, rects);
    }

    ctx.data_mut(|d| {
        d.insert_temp(engaged_id, (opened, engaged));
        d.insert_temp(grace_id, grace);
        d.insert_temp(last_sub_id, rendered_sub.map(|(i, r)| (opened, i, r)));
    });
    if let Some(st) = menu_slot.as_mut() {
        st.key = key;
        st.sub = child;
        st.sub_key = sub_key;
    }
    (None, rects)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_action<'a>(
        rows: &'a [DocTabMenuRow],
        act: DocTabMenuAction,
    ) -> Option<&'a DocTabMenuRow> {
        for r in rows {
            if r.act == Some(act) {
                return Some(r);
            }
            if let Some(hit) = find_action(&r.children, act) {
                return Some(hit);
            }
        }
        None
    }

    #[test]
    fn doc_tab_menu_enablement_reflects_saved_untitled_pinned_and_collab_states() {
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let untitled = DocTabMenuSnapshot {
            pinned: false,
            has_path: false,
            has_unsaved_changes: true,
            saving: false,
            loading: false,
            csv_exporting: false,
            collaborating: false,
            rename_disabled_reason: None,
            any_dirty_saveable: true,
            closeable_other_count: 0,
            closeable_left_count: 0,
            closeable_right_count: 0,
            closeable_all_count: 1,
            can_reopen_closed: false,
            has_resign: false,
        };
        let rows = build_doc_tab_menu_rows(&untitled);
        assert_eq!(
            find_action(&rows, DocTabMenuAction::TogglePinTab).unwrap().label,
            "固定标签页"
        );
        assert!(find_action(&rows, DocTabMenuAction::RenameTab).unwrap().enabled);
        assert!(find_action(&rows, DocTabMenuAction::SaveTab).unwrap().enabled);
        assert!(find_action(&rows, DocTabMenuAction::SaveAllTabs).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::ReloadFromDisk).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::RevealInExplorer).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::CopyFilePath).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::CopyFolderPath).unwrap().enabled);
        assert!(find_action(&rows, DocTabMenuAction::CopyFileName).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::OpenVersionHistory).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::CloseOtherTabs).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::CloseTabsToLeft).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::CloseTabsToRight).unwrap().enabled);
        assert!(find_action(&rows, DocTabMenuAction::CloseAllTabs).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::ReopenClosedTab).unwrap().enabled);

        let saved_pinned = DocTabMenuSnapshot {
            pinned: true,
            has_path: true,
            has_unsaved_changes: false,
            saving: false,
            loading: false,
            csv_exporting: false,
            collaborating: false,
            rename_disabled_reason: None,
            any_dirty_saveable: false,
            closeable_other_count: 2,
            closeable_left_count: 1,
            closeable_right_count: 1,
            closeable_all_count: 2,
            can_reopen_closed: true,
            has_resign: true,
        };
        let rows2 = build_doc_tab_menu_rows(&saved_pinned);
        let pin = find_action(&rows2, DocTabMenuAction::TogglePinTab).unwrap();
        assert_eq!(pin.label, "取消固定标签页");
        assert!(pin.checked);
        assert_eq!(
            find_action(&rows2, DocTabMenuAction::SaveTab).unwrap().label,
            "保存并重新签名…"
        );
        assert!(find_action(&rows2, DocTabMenuAction::ReloadFromDisk).unwrap().enabled);
        assert!(find_action(&rows2, DocTabMenuAction::RevealInExplorer).unwrap().enabled);
        assert!(find_action(&rows2, DocTabMenuAction::CopyFilePath).unwrap().enabled);
        assert!(find_action(&rows2, DocTabMenuAction::CopyFolderPath).unwrap().enabled);
        assert!(find_action(&rows2, DocTabMenuAction::OpenVersionHistory).unwrap().enabled);
        assert!(!find_action(&rows2, DocTabMenuAction::SaveAllTabs).unwrap().enabled);
        assert!(find_action(&rows2, DocTabMenuAction::CloseOtherTabs).unwrap().enabled);
        assert!(find_action(&rows2, DocTabMenuAction::CloseTabsToLeft).unwrap().enabled);
        assert!(find_action(&rows2, DocTabMenuAction::CloseTabsToRight).unwrap().enabled);
        assert!(find_action(&rows2, DocTabMenuAction::ReopenClosedTab).unwrap().enabled);

        let collab_guest = DocTabMenuSnapshot {
            has_path: true,
            collaborating: true,
            rename_disabled_reason: Some("协作中的工作簿暂不支持直接重命名".into()),
            ..saved_pinned
        };
        let rows3 = build_doc_tab_menu_rows(&collab_guest);
        assert!(!find_action(&rows3, DocTabMenuAction::RenameTab).unwrap().enabled);
        assert!(!find_action(&rows3, DocTabMenuAction::ReloadFromDisk).unwrap().enabled);
    }

    #[test]
    fn strip_menu_respects_reopen_save_all_and_close_all_enablement() {
        let empty = DocTabMenuSnapshot::default();
        let rows = build_doc_tab_strip_menu_rows(&empty);
        assert!(find_action(&rows, DocTabMenuAction::NewBlankTab).unwrap().enabled);
        assert!(find_action(&rows, DocTabMenuAction::OpenFile).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::ReopenClosedTab).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::SaveAllTabs).unwrap().enabled);
        assert!(!find_action(&rows, DocTabMenuAction::CloseAllTabs).unwrap().enabled);
        assert!(find_action(&rows, DocTabMenuAction::SpawnNewWindow).unwrap().enabled);
    }
}

#[cfg(test)]
mod m5p2c_n1210;
