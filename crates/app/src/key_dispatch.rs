//! 纯键盘快捷键意图分类与 KeyTips 状态机模块（M2-3c 窄接口拆离）。
//!
//! 约束：
//! - 生产代码严禁出现 `SheetApp` 标识符，仅读取轻量状态快照与 `egui` 按键快照，返回纯意图枚举或状态机结果；
//! - 严格保持与主网格键盘分发的优先级顺序一致，便于在不构造完整窗口的前提下做高覆盖单元测试。

use eframe::egui::{self, Key};

use crate::ribbon;

/// 逐次保留按下事件的顺序和自带修饰键。位置只对同一份、尚未改动的事件列表有效。
pub(crate) fn key_presses(
    input: &egui::InputState,
) -> impl Iterator<Item = (usize, Key, egui::Modifiers)> + '_ {
    input.events.iter().enumerate().filter_map(|(index, event)| {
        if let egui::Event::Key { key, pressed: true, modifiers, .. } = event {
            Some((index, *key, *modifiers))
        } else {
            None
        }
    })
}

/// 取该键第一次按下时的状态，包括明确无修饰的情况。后续松键或再按不改变这次输入。
pub(crate) fn press_modifiers(input: &egui::InputState, key: Key) -> Option<egui::Modifiers> {
    key_presses(input).find_map(|(_, k, modifiers)| (k == key).then_some(modifiers))
}

/// 键盘分发阶段所需的只读界面状态快照。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct KeyDispatchContext {
    pub(crate) editing: bool,
    pub(crate) editing_is_formula: bool,
    pub(crate) dialog_modal: bool,
    pub(crate) fmt_dlg: bool,
    pub(crate) profile_open: bool,
    pub(crate) about_open: bool,
    pub(crate) help_open: bool,
    pub(crate) filter_popup_open: bool,
    pub(crate) pivot_grid_filter_open: bool,
    pub(crate) palette_open: bool,
    pub(crate) find_open: bool,
    pub(crate) ai_open: bool,
    pub(crate) ctx_menu_open: bool,
    pub(crate) has_active_drag: bool,
    pub(crate) has_painter_or_merge_pending: bool,
    pub(crate) has_extra_sel: bool,
    pub(crate) has_clip: bool,
    pub(crate) has_tb_sel: bool,
    pub(crate) tabs_len: usize,
    pub(crate) wants_keyboard_input: bool,
}

/// 单帧键盘与指针只读输入快照（可由 `egui::Context` 采集，也可在单元测试中直接构造）。
#[derive(Clone, Debug, Default)]
pub(crate) struct KeyFrameSnapshot {
    pub(crate) modifiers: egui::Modifiers,
    pub(crate) pressed_keys: Vec<Key>,
    /// 按事件顺序保留每次按下，包括同一个键在一帧内用不同修饰键再次按下。
    pub(crate) key_modifiers: Vec<(Key, egui::Modifiers)>,
    /// 任一 `Event::Key { key: ArrowDown, pressed: true, modifiers, .. }` 自带 `modifiers.alt`。
    /// 合成/远端会话里 `InputState.modifiers` 可能未同步，因此保留事件级判定。
    pub(crate) event_alt_down: bool,
    pub(crate) copy_evt: bool,
    pub(crate) cut_evt: bool,
    pub(crate) paste_evt: bool,
    pub(crate) pointer_any_click: bool,
    pub(crate) pointer_any_down: bool,
    pub(crate) has_text_event: bool,
}

impl KeyFrameSnapshot {
    /// 单次锁定 `ctx.input(...)` 采集本帧所有键盘与点击事件快照。
    pub(crate) fn from_egui(ctx: &egui::Context) -> Self {
        ctx.input(|i| {
            let mut pressed_keys = Vec::new();
            let mut key_modifiers: Vec<(Key, egui::Modifiers)> = Vec::new();
            let mut event_alt_down = false;
            let mut copy_evt = false;
            let mut cut_evt = false;
            let mut paste_evt = false;
            let mut has_text_event = false;
            for ev in &i.events {
                match ev {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => {
                        if !pressed_keys.contains(key) {
                            pressed_keys.push(*key);
                        }
                        key_modifiers.push((*key, *modifiers));
                        if *key == Key::ArrowDown && modifiers.alt {
                            event_alt_down = true;
                        }
                    }
                    egui::Event::Copy => copy_evt = true,
                    egui::Event::Cut => cut_evt = true,
                    egui::Event::Paste(_) => paste_evt = true,
                    egui::Event::Text(t) if !t.is_empty() => has_text_event = true,
                    _ => {}
                }
            }
            Self {
                modifiers: i.modifiers,
                pressed_keys,
                key_modifiers,
                event_alt_down,
                copy_evt,
                cut_evt,
                paste_evt,
                pointer_any_click: i.pointer.any_click(),
                pointer_any_down: i.pointer.any_down() || i.pointer.any_pressed(),
                has_text_event,
            }
        })
    }

    /// 是否存在任意非 Alt 按键、其他修饰键、文本/剪贴板事件或指针点击/按下（用于判定 Alt 组合键，防止误触 KeyTips）。
    #[inline]
    pub(crate) fn has_alt_chord_activity(&self) -> bool {
        let other_mod = self.modifiers.ctrl
            || self.modifiers.command
            || self.modifiers.mac_cmd
            || self.modifiers.shift;
        other_mod
            || !self.pressed_keys.is_empty()
            || self.event_alt_down
            || self.copy_evt
            || self.cut_evt
            || self.paste_evt
            || self.pointer_any_click
            || self.pointer_any_down
            || self.has_text_event
    }

    #[inline]
    pub(crate) fn key_pressed(&self, key: Key) -> bool {
        self.pressed_keys.contains(&key)
    }

    #[inline]
    pub(crate) fn modifiers_for(&self, key: Key) -> egui::Modifiers {
        self.key_modifiers
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(self.modifiers, |(_, ev_m)| *ev_m)
    }

    #[inline]
    pub(crate) fn has_ctrl(m: egui::Modifiers) -> bool {
        m.command || (!cfg!(target_os = "macos") && m.ctrl)
    }

    #[inline]
    fn press(&self, key: Key) -> Option<egui::Modifiers> {
        // 仅旧的手工快照不带 key_modifiers。真实按下即使无修饰，也不能借帧末或下次的状态。
        self.key_pressed(key).then(|| self.modifiers_for(key))
    }

    fn ctrl_press(&self, key: Key) -> Option<egui::Modifiers> {
        self.press(key).filter(|m| Self::has_ctrl(*m) && !m.alt)
    }

    fn ctrl(&self, key: Key) -> bool {
        self.ctrl_press(key).is_some_and(|m| !m.shift)
    }

    fn ctrl_shift(&self, key: Key) -> bool {
        self.ctrl_press(key).is_some_and(|m| m.shift)
    }

    /// 冒号也可由键盘布局直接上报，保留时间快捷键优先于日期的顺序。
    pub(crate) fn datetime_press(&self) -> Option<(Key, bool)> {
        if self.ctrl_press(Key::Colon).is_some() {
            Some((Key::Colon, true))
        } else {
            self.ctrl_press(Key::Semicolon).map(|m| (Key::Semicolon, m.shift))
        }
    }

    /// IME 护栏可能已移除或修改事件，不能沿用护栏前的位置，也不应吞掉后续的同名键。
    pub(crate) fn consume_press(&self, input: &mut egui::InputState, key: Key) -> bool {
        let Some(expected) = self.press(key) else { return false };
        let hit = key_presses(input).find(|&(_, k, _)| k == key);
        if let Some((index, _, modifiers)) = hit && modifiers == expected {
            input.events.remove(index);
            true
        } else {
            false
        }
    }

    pub(crate) fn arrow_modifiers(&self) -> Option<egui::Modifiers> {
        self.pressed_keys.iter().find(|&&key| {
            matches!(key, Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight)
        }).map(|&key| self.modifiers_for(key))
    }
}

// ============================================================================
// 1. 前置全局按键（模态门禁之前）与编辑态按键分类
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreModalAction {
    /// F4 在编辑态触发：交给主程序调用 `handle_f4_in_edit()`，若未消费则继续走编辑态后续分支。
    EditF4,
    RepeatLastAction,
    FindNext { backwards: bool },
    RecalcSheet,
    RecalcAll,
    OpenProof,
    OpenNoteEditor,
    AddSheet,
    OpenCellContextMenu,
    /// 右键菜单打开时拦截所有按键，防止穿透到网格。
    BlockForContextMenu,
    CancelActiveDrag,
    CancelPainterOrMergePending,
    CancelClipOrExtraSel,
    ToggleAiAssistant,
    /// 焦点在普通控件上按 Tab：先交出控件焦点并安排帧末清焦，本帧继续执行网格 Tab 移动。
    SurrenderFocusForGridTab,
    /// 焦点在对话框/查找框/命令面板/AI 面板控件上：不按网格快捷键解释。
    YieldToFocusedWidget,
    Continue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreModalDecision {
    /// Ctrl+F1 切换功能区折叠（不提前返回，按既有语义继续往下走）。
    pub(crate) toggle_ribbon_collapsed: bool,
    pub(crate) action: PreModalAction,
}

#[inline]
pub(crate) fn is_toggle_ai_shortcut(ctx: &KeyDispatchContext, snap: &KeyFrameSnapshot) -> bool {
    !ctx.editing && !ctx.dialog_modal && snap.ctrl_shift(Key::A)
}

/// 阶段 0：右键菜单 / 模态遮罩之前的全局高频按键分类。
pub(crate) fn classify_pre_modal(
    ctx: &KeyDispatchContext,
    snap: &KeyFrameSnapshot,
) -> PreModalDecision {
    let toggle_ribbon_collapsed = snap.press(Key::F1).is_some_and(KeyFrameSnapshot::has_ctrl);
    let shift_only = |key| snap.press(key).is_some_and(|m| {
        m.shift && !KeyFrameSnapshot::has_ctrl(m) && !m.alt
    });

    // Ctrl+F4, Alt+F4 and Shift+F4 are other commands and must not repeat an edit.
    let bare_f4 = snap.press(Key::F4).is_some_and(|m| m.is_none());

    let action = if bare_f4 && ctx.editing {
        PreModalAction::EditF4
    } else if bare_f4
        && !ctx.editing
        && !ctx.dialog_modal
        && !ctx.wants_keyboard_input
    {
        PreModalAction::RepeatLastAction
    } else if !ctx.editing
        && !ctx.dialog_modal
        && !ctx.palette_open
        && !ctx.ai_open
        && let Some(m) = snap.press(Key::F3)
        && !KeyFrameSnapshot::has_ctrl(m)
        && !m.alt
    {
        PreModalAction::FindNext { backwards: m.shift }
    } else if !ctx.editing && let Some(m) = snap.press(Key::F9) {
        if m.shift {
            PreModalAction::RecalcSheet
        } else {
            PreModalAction::RecalcAll
        }
    } else if !ctx.editing
        && !ctx.dialog_modal
        && !ctx.wants_keyboard_input
        && snap.press(Key::F7) == Some(egui::Modifiers::NONE)
    {
        PreModalAction::OpenProof
    } else if !ctx.editing
        && !ctx.dialog_modal
        && !ctx.wants_keyboard_input
        && shift_only(Key::F2)
    {
        PreModalAction::OpenNoteEditor
    } else if !ctx.editing
        && !ctx.dialog_modal
        && !ctx.wants_keyboard_input
        && shift_only(Key::F11)
    {
        PreModalAction::AddSheet
    } else if !ctx.editing && !ctx.ctx_menu_open && snap.press(Key::F10).is_some_and(|m| m.shift) {
        PreModalAction::OpenCellContextMenu
    } else if ctx.ctx_menu_open {
        PreModalAction::BlockForContextMenu
    } else if !ctx.editing
        && !ctx.dialog_modal
        && ctx.has_active_drag
        && snap.key_pressed(Key::Escape)
    {
        PreModalAction::CancelActiveDrag
    } else if !ctx.editing
        && !ctx.dialog_modal
        && ctx.has_painter_or_merge_pending
        && snap.key_pressed(Key::Escape)
    {
        PreModalAction::CancelPainterOrMergePending
    } else if !ctx.editing
        && !ctx.dialog_modal
        && (ctx.has_extra_sel || ctx.has_clip)
        && snap.key_pressed(Key::Escape)
    {
        PreModalAction::CancelClipOrExtraSel
    } else if is_toggle_ai_shortcut(ctx, snap) {
        PreModalAction::ToggleAiAssistant
    } else if !ctx.editing && ctx.wants_keyboard_input {
        if snap.key_pressed(Key::Tab)
            && !ctx.palette_open
            && !ctx.find_open
            && !ctx.dialog_modal
            && !ctx.ai_open
            && !ctx.filter_popup_open
            && !ctx.pivot_grid_filter_open
        {
            PreModalAction::SurrenderFocusForGridTab
        } else {
            PreModalAction::YieldToFocusedWidget
        }
    } else {
        PreModalAction::Continue
    };

    PreModalDecision {
        toggle_ribbon_collapsed,
        action,
    }
}

/// 编辑态专用网格层拦截意图（在调用方校验 `!ed.guard_ime_keys(ctx)` 后派发）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditKeyIntent {
    Escape,
    SwitchTabForRef { backwards: bool },
    CommitAndFlashFill,
    OpenFormatFont,
    InsertCurrentDatetime { time: bool },
    None,
}

pub(crate) fn classify_editing_key(
    ctx: &KeyDispatchContext,
    snap: &KeyFrameSnapshot,
) -> EditKeyIntent {
    if snap.key_pressed(Key::Escape) {
        EditKeyIntent::Escape
    } else if ctx.tabs_len > 1
        && ctx.editing_is_formula
        && let Some(m) = snap.ctrl_press(Key::Tab)
    {
        EditKeyIntent::SwitchTabForRef { backwards: m.shift }
    } else if snap.ctrl(Key::E) {
        EditKeyIntent::CommitAndFlashFill
    } else if !ctx.editing_is_formula && snap.ctrl(Key::Num1) {
        EditKeyIntent::OpenFormatFont
    } else if let Some((_, time)) = snap.datetime_press() {
        EditKeyIntent::InsertCurrentDatetime { time }
    } else {
        EditKeyIntent::None
    }
}

/// 是否存在应阻止网格键盘穿透的模态对话框/独立弹窗。
#[inline]
pub(crate) fn is_modal_blocked(ctx: &KeyDispatchContext) -> bool {
    ctx.dialog_modal
        || ctx.fmt_dlg
        || ctx.profile_open
        || ctx.about_open
        || ctx.help_open
        || ctx.filter_popup_open
        || ctx.pivot_grid_filter_open
}

/// 序列下拉打开时的键盘导航意图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DvKeyIntent {
    Close,
    MoveNext,
    MovePrev,
    Accept,
    None,
}

pub(crate) fn classify_dv_dropdown_key(
    snap: &KeyFrameSnapshot,
    item_count: usize,
) -> DvKeyIntent {
    if snap.key_pressed(Key::Escape) {
        DvKeyIntent::Close
    } else if item_count > 0 && snap.key_pressed(Key::ArrowDown) {
        DvKeyIntent::MoveNext
    } else if item_count > 0 && snap.key_pressed(Key::ArrowUp) {
        DvKeyIntent::MovePrev
    } else if item_count > 0 && snap.key_pressed(Key::Enter) {
        DvKeyIntent::Accept
    } else {
        DvKeyIntent::None
    }
}

// ============================================================================
// 2. KeyTips 之前的网格快捷键分类
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GridShortcutIntent {
    RibbonAction(&'static str),
    SelectRegionOrAll,
    StartFilter,
    AutoSum,
    OpenHyperlinkDialog,
    SwitchTab { backwards: bool },
    InsertCurrentDatetime { time: bool },
    SelectWholeCol,
    SelectWholeRow,
    SelectVisibleCells,
    PivotRefresh { all: bool },
    OpenGotoDialog,
    JumpPrecedents { all: bool },
    JumpDependents { all: bool },
    ClearBorders,
    DeleteCellsOrAxis,
    InsertCellsOrAxis,
    OutlineGroup { group: bool },
    SetRowsHidden { unhide: bool },
    SetColsHidden { unhide: bool },
    ApplyNumberFormat { format: &'static str, label: &'static str },
    DeleteSelectedTextbox,
    None,
}

/// 文件级快捷键（Ctrl+S/Z/Y）之后、KeyTips 状态机之前的网格常用快捷键分类。
pub(crate) fn classify_grid_shortcut(
    ctx: &KeyDispatchContext,
    snap: &KeyFrameSnapshot,
) -> GridShortcutIntent {
    let alt_press = |key| snap.press(key).filter(|m| m.alt && !KeyFrameSnapshot::has_ctrl(*m));

    if snap.ctrl_press(Key::B).is_some() {
        return GridShortcutIntent::RibbonAction("Bold");
    }
    if snap.ctrl_press(Key::I).is_some() {
        return GridShortcutIntent::RibbonAction("Italic");
    }
    if snap.ctrl_press(Key::U).is_some() {
        return GridShortcutIntent::RibbonAction("Underline");
    }
    if snap.ctrl(Key::A) {
        return GridShortcutIntent::SelectRegionOrAll;
    }
    if snap.ctrl_shift(Key::L) {
        return GridShortcutIntent::StartFilter;
    }
    if alt_press(Key::Equals).is_some() || alt_press(Key::Plus).is_some() {
        return GridShortcutIntent::AutoSum;
    }
    if snap.ctrl(Key::K) {
        return GridShortcutIntent::OpenHyperlinkDialog;
    }
    if snap.ctrl(Key::T) {
        return GridShortcutIntent::RibbonAction("InsertTable");
    }
    if ctx.tabs_len > 1 && let Some(m) = snap.ctrl_press(Key::Tab) {
        return GridShortcutIntent::SwitchTab { backwards: m.shift };
    }
    if let Some((_, time)) = snap.datetime_press() {
        return GridShortcutIntent::InsertCurrentDatetime { time };
    }
    if let Some(m) = snap.press(Key::Space) {
        if KeyFrameSnapshot::has_ctrl(m) {
            return GridShortcutIntent::SelectWholeCol;
        }
        if m.shift {
            return GridShortcutIntent::SelectWholeRow;
        }
    }
    // Alt+;：选中可见单元格（必须在 KeyTips 之前拦截，避免 Alt 弹出菜单提示）
    if alt_press(Key::Semicolon).is_some_and(|m| !m.shift) {
        return GridShortcutIntent::SelectVisibleCells;
    }
    if let Some(m) = snap.press(Key::F5) && m.alt && !m.shift {
        return GridShortcutIntent::PivotRefresh {
            all: KeyFrameSnapshot::has_ctrl(m),
        };
    }
    if snap.key_pressed(Key::F5) || snap.ctrl_press(Key::G).is_some() {
        return GridShortcutIntent::OpenGotoDialog;
    }
    if let Some(m) = snap.ctrl_press(Key::OpenBracket) {
        return GridShortcutIntent::JumpPrecedents { all: m.shift };
    }
    if let Some(m) = snap.ctrl_press(Key::CloseBracket) {
        return GridShortcutIntent::JumpDependents { all: m.shift };
    }
    // Ctrl+Shift+-：清除选中区域所有边框（先于 Ctrl+- 拦截）
    if let Some(m) = snap.ctrl_press(Key::Minus) {
        return if m.shift {
            GridShortcutIntent::ClearBorders
        } else {
            GridShortcutIntent::DeleteCellsOrAxis
        };
    }
    if snap.ctrl_shift(Key::Equals) || snap.ctrl_press(Key::Plus).is_some() {
        return GridShortcutIntent::InsertCellsOrAxis;
    }
    // Shift+Alt+→ 组合行/列；Shift+Alt+← 取消组合（Excel 分级显示快捷键）
    if alt_press(Key::ArrowRight).is_some_and(|m| m.shift) {
        return GridShortcutIntent::OutlineGroup { group: true };
    }
    if alt_press(Key::ArrowLeft).is_some_and(|m| m.shift) {
        return GridShortcutIntent::OutlineGroup { group: false };
    }
    if let Some(m) = snap.ctrl_press(Key::Num9) {
        return GridShortcutIntent::SetRowsHidden { unhide: m.shift };
    }
    if let Some(m) = snap.ctrl_press(Key::Num0) {
        return GridShortcutIntent::SetColsHidden { unhide: m.shift };
    }
    // Ctrl+Shift+1..6 / ~ / 7：高频数字格式与外框线快捷键（先于 Ctrl+1 拦截）
    if snap.ctrl_shift(Key::Num7) {
        return GridShortcutIntent::RibbonAction("BorderOuter");
    }
    if snap.ctrl_shift(Key::Backtick) {
        return GridShortcutIntent::RibbonAction("NumberFormat:General");
    }
    for (key, format, label) in [
        (Key::Num1, "#,##0.00", "数值格式 (#,##0.00)"),
        (Key::Num2, "hh:mm:ss", "时间格式 (hh:mm:ss)"),
        (Key::Num3, "yyyy/mm/dd", "日期格式 (yyyy/mm/dd)"),
        (Key::Num4, "¥#,##0.00", "货币格式 (¥#,##0.00)"),
        (Key::Num5, "0%", "百分比格式 (0%)"),
        (Key::Num6, "0.00E+00", "科学记数格式 (0.00E+00)"),
    ] {
        if snap.ctrl_shift(key) {
            return GridShortcutIntent::ApplyNumberFormat { format, label };
        }
    }
    // 选中文本框时 Delete/Backspace 删掉它
    if !ctx.editing
        && !ctx.wants_keyboard_input
        && ctx.has_tb_sel
        && (snap.key_pressed(Key::Delete) || snap.key_pressed(Key::Backspace))
    {
        return GridShortcutIntent::DeleteSelectedTextbox;
    }

    GridShortcutIntent::None
}

// ============================================================================
// 3. KeyTips 状态机与功能区命令收集器
// ============================================================================

/// 收集指定 Ribbon 页签下所有带 `keytip` 的候选条目 `(keytip, onAction, control_id)`。
pub(crate) fn collect_ribbon_keytip_candidates(tab: &ribbon::Tab) -> Vec<(String, String, String)> {
    fn collect_menu(items: &[ribbon::MenuNode], out: &mut Vec<(String, String, String)>) {
        for it in items {
            match it {
                ribbon::MenuNode::Button(c) | ribbon::MenuNode::Toggle(c) => {
                    if let Some(k) = &c.keytip {
                        out.push((k.clone(), c.action().to_string(), c.id.clone()));
                    }
                }
                ribbon::MenuNode::Menu(sub) => {
                    if let Some(k) = &sub.ctl.keytip {
                        if !sub.ctl.action().is_empty() {
                            out.push((
                                k.clone(),
                                sub.ctl.action().to_string(),
                                sub.ctl.id.clone(),
                            ));
                        }
                    }
                    collect_menu(&sub.items, out);
                }
                ribbon::MenuNode::Separator => {}
            }
        }
    }
    fn collect(nodes: &[ribbon::Node], out: &mut Vec<(String, String, String)>) {
        for n in nodes {
            match n {
                ribbon::Node::Button(c) | ribbon::Node::Toggle(c) => {
                    if let Some(k) = &c.keytip {
                        out.push((k.clone(), c.action().to_string(), c.id.clone()));
                    }
                }
                ribbon::Node::Split { ctl, menu } => {
                    if let Some(k) = &ctl.keytip {
                        out.push((k.clone(), ctl.action().to_string(), ctl.id.clone()));
                    }
                    collect_menu(&menu.items, out);
                }
                ribbon::Node::DropDown { ctl, .. }
                | ribbon::Node::Gallery { ctl, .. }
                | ribbon::Node::ComboBox { ctl, .. }
                | ribbon::Node::EditBox { ctl, .. }
                | ribbon::Node::Slider { ctl, .. } => {
                    if let Some(k) = &ctl.keytip {
                        out.push((k.clone(), ctl.action().to_string(), ctl.id.clone()));
                    }
                }
                ribbon::Node::Menu(m) => {
                    if m.ctl.enabled && let Some(k) = &m.ctl.keytip {
                        if !m.ctl.action().is_empty() {
                            out.push((k.clone(), m.ctl.action().to_string(), m.ctl.id.clone()));
                        }
                    }
                    collect_menu(&m.items, out);
                }
                ribbon::Node::Box { children, .. } => collect(children, out),
                ribbon::Node::Label(_) | ribbon::Node::Spacer(_) | ribbon::Node::Separator => {}
            }
        }
    }
    let mut flat = Vec::new();
    for g in &tab.groups {
        collect(&g.children, &mut flat);
    }
    flat
}

/// 过滤并规范化 KeyTips 命令表：转大写、过滤不可见/禁用项、重写边框 B 序列并去重。
pub(crate) fn filter_keytip_actions<F>(
    raw: Vec<(String, String, String)>,
    mut is_visible_enabled: F,
) -> Vec<(String, String)>
where
    F: FnMut(&str) -> bool,
{
    let mut out = Vec::new();
    for (k, action, id) in raw {
        let k = k.to_ascii_uppercase();
        if k.is_empty() || action.is_empty() || !is_visible_enabled(&id) {
            continue;
        }
        // 边框拆分按钮的 keytip B 对应菜单里的“所有框线”，而不是主按钮的下框线
        let action = if k == "B" && matches!(action.as_str(), "BorderBottom" | "BordersDefault") {
            "BordersAll".to_string()
        } else {
            action
        };
        if out.iter().any(|(x, _): &(String, String)| *x == k) {
            continue;
        }
        out.push((k, action));
    }
    out
}

/// 读取当前帧按下的单个无修饰字母/数字键（供 KeyTips 第二阶段命令匹配使用）。
pub(crate) fn pressed_key_char(snap: &KeyFrameSnapshot) -> Option<char> {
    if snap.modifiers.alt || KeyFrameSnapshot::has_ctrl(snap.modifiers) || snap.modifiers.shift {
        return None;
    }
    const KEYS: &[(Key, char)] = &[
        (Key::A, 'A'),
        (Key::B, 'B'),
        (Key::C, 'C'),
        (Key::D, 'D'),
        (Key::E, 'E'),
        (Key::F, 'F'),
        (Key::G, 'G'),
        (Key::H, 'H'),
        (Key::I, 'I'),
        (Key::J, 'J'),
        (Key::K, 'K'),
        (Key::L, 'L'),
        (Key::M, 'M'),
        (Key::N, 'N'),
        (Key::O, 'O'),
        (Key::P, 'P'),
        (Key::Q, 'Q'),
        (Key::R, 'R'),
        (Key::S, 'S'),
        (Key::T, 'T'),
        (Key::U, 'U'),
        (Key::V, 'V'),
        (Key::W, 'W'),
        (Key::X, 'X'),
        (Key::Y, 'Y'),
        (Key::Z, 'Z'),
        (Key::Num0, '0'),
        (Key::Num1, '1'),
        (Key::Num2, '2'),
        (Key::Num3, '3'),
        (Key::Num4, '4'),
        (Key::Num5, '5'),
        (Key::Num6, '6'),
        (Key::Num7, '7'),
        (Key::Num8, '8'),
        (Key::Num9, '9'),
    ];
    snap.pressed_keys.iter().find_map(|key| {
        KEYS.iter().find(|(k, _)| k == key).map(|(_, ch)| *ch)
    })
}

/// 仅在 KeyTips 已激活时逐次取键。遇到独立文字或输入法事件，后续输入仍归编辑器。
/// 成功命中后只移除这次按下和紧接的单字符文本，保留相同字符的再次键入。
pub(crate) fn next_keytip_press(
    input: &egui::InputState,
) -> Option<(KeyFrameSnapshot, std::ops::Range<usize>)> {
    let (index, key, modifiers) = key_presses(input).next()?;
    if input.events[..index].iter().any(|event| {
        match event {
            egui::Event::Ime(egui::ImeEvent::Disabled) => false,
            egui::Event::Ime(egui::ImeEvent::Preedit(s)) => !s.is_empty(),
            egui::Event::Text(_) | egui::Event::Ime(_) | egui::Event::Paste(_) => true,
            _ => false,
        }
    }) {
        return None;
    }
    let press = KeyFrameSnapshot {
        modifiers,
        pressed_keys: vec![key],
        ..KeyFrameSnapshot::default()
    };
    let paired = matches!(
        input.events.get(index + 1),
        Some(egui::Event::Text(text)) if text.len() == 1
            && pressed_key_char(&press) == text.chars().next().map(|ch| ch.to_ascii_uppercase())
    );
    Some((press, index..index + 1 + usize::from(paired)))
}

/// Consume only auto-repeats of an already handled KeyTip, never a new
/// press of the same letter. A release, missed release or focus loss ends it.
pub(crate) fn filter_keytip_repeats(
    input: &mut egui::InputState,
    held: &mut Vec<Key>,
    from: usize,
) {
    if !input.focused {
        held.clear();
        return;
    }
    let mut index = 0;
    let mut paired = None::<Key>;
    input.events.retain(|event| {
        index += 1;
        if index <= from {
            return true;
        }
        if let Some(key) = paired.take()
            && let egui::Event::Text(s) = event
            && s.eq_ignore_ascii_case(key.name())
        {
            return false;
        }
        if let egui::Event::Key { key, pressed, repeat, modifiers, .. } = event
            && held.contains(key)
        {
            if *pressed && *repeat && !modifiers.alt && !KeyFrameSnapshot::has_ctrl(*modifiers) {
                paired = Some(*key);
                return false;
            }
            held.retain(|k| k != key);
        }
        true
    });
}

/// 读取 KeyTips 第一阶段的页签字母映射（F=0 文件后台，H=1..Y=8 功能区页签）。
pub(crate) fn keytip_tab_choice(snap: &KeyFrameSnapshot) -> Option<usize> {
    let m = snap.modifiers;
    if m.alt || KeyFrameSnapshot::has_ctrl(m) || m.shift {
        return None;
    }
    for (k, idx) in [
        (Key::F, 0usize),
        (Key::H, 1),
        (Key::N, 2),
        (Key::P, 3),
        (Key::M, 4),
        (Key::A, 5),
        (Key::R, 6),
        (Key::W, 7),
        (Key::Y, 8),
    ] {
        if snap.key_pressed(k) {
            return Some(idx);
        }
    }
    None
}

/// KeyTips 状态机字段视图（与 `ChromeState` 对齐）。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct KeyTipsState {
    pub(crate) active: bool,
    pub(crate) tab: Option<usize>,
    pub(crate) prefix: String,
    pub(crate) alt_down: bool,
    pub(crate) alt_chord_used: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyTipsOutcome {
    /// 未命中提前返回动作（包括未激活、Esc 逐级返回、鼠标点击取消）。
    Continue,
    /// 命令级 KeyTips 消费了本次按键（Backspace 退字或前缀收窄），调用方应立即返回。
    Consumed,
    /// 第一阶段按 F 进入「文件」后台视图。
    OpenBackstage,
    /// 第一阶段选中功能区页签（1..=8）并进入命令级 KeyTips。
    SelectTab(usize),
    /// 第二阶段命中完整序列，执行对应 Ribbon onAction 并立即返回。
    TriggerRibbonAction(String),
}

/// 推进 KeyTips 状态机一帧：仅在纯裸 Alt 抬起（按下期间未触发任何其他键、修饰键或点击）时切换开关，
/// 避免 `Alt+=`、`Ctrl+Alt+V`、`Alt+Down` 等组合键误激活或滞留；支持 Esc 逐级退回、鼠标点击关闭、
/// 第一阶段页签字母切换，以及第二阶段前缀收窄 / Backspace 回退 / 精确命中执行。
pub(crate) fn step_keytips(
    state: &mut KeyTipsState,
    snap: &KeyFrameSnapshot,
    actions_fn: impl FnOnce() -> Vec<(String, String)>,
) -> KeyTipsOutcome {
    let alt_now = snap.modifiers.alt;
    let chord_now = snap.has_alt_chord_activity();
    if alt_now {
        if !state.alt_down {
            state.alt_down = true;
            state.alt_chord_used = chord_now;
        } else if chord_now {
            state.alt_chord_used = true;
        }
        if state.alt_chord_used {
            state.active = false;
            state.tab = None;
            state.prefix.clear();
        }
        return KeyTipsOutcome::Continue;
    }
    if state.alt_down {
        let bare_release = !state.alt_chord_used && !chord_now;
        state.alt_down = false;
        state.alt_chord_used = false;
        if bare_release {
            state.active = !state.active;
            state.tab = None;
            state.prefix.clear();
            return KeyTipsOutcome::Continue;
        }
    } else {
        state.alt_chord_used = false;
    }

    if !state.active {
        return KeyTipsOutcome::Continue;
    }

    // Esc 逐级返回：命令前缀 → 命令级 → 页签级 → 关闭
    if snap.key_pressed(Key::Escape) {
        if !state.prefix.is_empty() {
            state.prefix.clear();
        } else if state.tab.take().is_some() {
            state.active = true;
        } else {
            state.active = false;
            state.prefix.clear();
        }
        return KeyTipsOutcome::Continue;
    }

    if snap.pointer_any_click {
        state.active = false;
        state.tab = None;
        state.prefix.clear();
        return KeyTipsOutcome::Continue;
    }

    if state.tab.is_some() {
        // 第二阶段：当前页签内按控件 keytip 序列执行命令。
        let actions = actions_fn();
        if snap.key_pressed(Key::Backspace) && !state.prefix.is_empty() {
            state.prefix.pop();
            return KeyTipsOutcome::Consumed;
        }
        if let Some(ch) = pressed_key_char(snap) {
            let cand = format!("{}{}", state.prefix, ch);
            if let Some(action) = actions
                .iter()
                .find(|(k, _)| k == &cand)
                .map(|(_, a)| a.clone())
            {
                state.active = false;
                state.tab = None;
                state.prefix.clear();
                return KeyTipsOutcome::TriggerRibbonAction(action);
            }
            if actions.iter().any(|(k, _)| k.starts_with(&cand)) {
                state.prefix = cand;
                return KeyTipsOutcome::Consumed;
            }
        }
        return KeyTipsOutcome::Continue;
    }

    // 第一阶段：页签字母
    if let Some(idx) = keytip_tab_choice(snap) {
        if idx == 0 {
            state.active = false;
            return KeyTipsOutcome::OpenBackstage;
        }
        state.tab = Some(idx);
        state.prefix.clear();
        return KeyTipsOutcome::SelectTab(idx);
    }

    KeyTipsOutcome::Continue
}

// ============================================================================
// 4. KeyTips 之后的剪贴板、导航、填充与网格基础移动分类
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PostKeyTipsIntent {
    Copy,
    Cut,
    Paste { values_only: bool },
    OpenFind { replace: bool },
    OpenPasteSpecial,
    JumpUsedCorner { home: bool, extend: bool },
    JumpRowStart { extend: bool },
    SwitchSheetRelative { delta: i32 },
    PageMove { down: bool, extend: bool },
    JumpDataEdge { dr: i64, dc: i64, extend: bool },
    OpenFormatDialog,
    RibbonAction(&'static str),
    FillCmd { down: bool },
    FlashFill,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PostKeyTipsDecision {
    /// Ctrl+` 切换显示公式（按既有逻辑不提前返回）。
    pub(crate) toggle_show_formulas: bool,
    pub(crate) intent: PostKeyTipsIntent,
}

/// KeyTips 之后的剪贴板、查找、整页/边缘跳转与填充快捷键分类。
pub(crate) fn classify_post_keytips(snap: &KeyFrameSnapshot) -> PostKeyTipsDecision {
    let toggle_show_formulas = snap.ctrl(Key::Backtick);

    // 原生剪贴板事件可能没有对应 Key（右键菜单、系统粘贴）。保持原有事件通路及其优先级。
    let copy_k = snap.press(Key::C).is_some_and(KeyFrameSnapshot::has_ctrl);
    let cut_k = snap.press(Key::X).is_some_and(KeyFrameSnapshot::has_ctrl);
    let paste = snap.press(Key::V).filter(|m| KeyFrameSnapshot::has_ctrl(*m));
    let paste_k = paste.is_some_and(|m| !m.shift && !m.alt);
    let paste_v_k = paste.is_some_and(|m| m.shift);
    let find_k = snap.ctrl_press(Key::F).is_some();
    let repl_k = snap.ctrl_press(Key::H).is_some();

    let intent = if copy_k || snap.copy_evt {
        PostKeyTipsIntent::Copy
    } else if cut_k || snap.cut_evt {
        PostKeyTipsIntent::Cut
    } else if paste_k || paste_v_k || snap.paste_evt {
        PostKeyTipsIntent::Paste {
            values_only: paste_v_k,
        }
    } else if find_k || repl_k {
        PostKeyTipsIntent::OpenFind { replace: repl_k }
    } else if paste.is_some_and(|m| m.alt) {
        PostKeyTipsIntent::OpenPasteSpecial
    } else if let Some(m) = snap.press(Key::Home) {
        if KeyFrameSnapshot::has_ctrl(m) {
            PostKeyTipsIntent::JumpUsedCorner { home: true, extend: m.shift }
        } else {
            PostKeyTipsIntent::JumpRowStart { extend: m.shift }
        }
    } else if let Some(m) = snap.press(Key::End) && KeyFrameSnapshot::has_ctrl(m) {
        PostKeyTipsIntent::JumpUsedCorner { home: false, extend: m.shift }
    } else if let Some(m) = snap.press(Key::PageDown).or_else(|| snap.press(Key::PageUp)) {
        let down = snap.key_pressed(Key::PageDown);
        if KeyFrameSnapshot::has_ctrl(m) {
            PostKeyTipsIntent::SwitchSheetRelative { delta: if down { 1 } else { -1 } }
        } else {
            PostKeyTipsIntent::PageMove { down, extend: m.shift }
        }
    } else if let Some(m) = snap.arrow_modifiers() && KeyFrameSnapshot::has_ctrl(m) {
        let moves = |key| snap.press(key) == Some(m);
        let dr = if moves(Key::ArrowDown) { 1 } else if moves(Key::ArrowUp) { -1 } else { 0 };
        let dc = if moves(Key::ArrowRight) { 1 } else if moves(Key::ArrowLeft) { -1 } else { 0 };
        PostKeyTipsIntent::JumpDataEdge { dr, dc, extend: m.shift }
    } else if snap.ctrl(Key::Num1) {
        PostKeyTipsIntent::OpenFormatDialog
    } else if snap.ctrl(Key::Num5) {
        PostKeyTipsIntent::RibbonAction("StrikeThrough")
    } else if snap.ctrl(Key::D) {
        PostKeyTipsIntent::FillCmd { down: true }
    } else if snap.ctrl(Key::R) {
        PostKeyTipsIntent::FillCmd { down: false }
    } else if snap.ctrl(Key::E) {
        PostKeyTipsIntent::FlashFill
    } else {
        PostKeyTipsIntent::None
    };

    PostKeyTipsDecision {
        toggle_show_formulas,
        intent,
    }
}

/// 方向键 / Enter / Tab / Delete / Backspace / F2 基础网格移动与编辑启动计划。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct GridMotionPlan {
    pub(crate) dr: i64,
    pub(crate) dc: i64,
    pub(crate) commit: bool,
    pub(crate) start_edit: bool,
    pub(crate) del_clear: bool,
    pub(crate) bksp_edit: bool,
    pub(crate) extend: bool,
}

pub(crate) fn classify_grid_motion(snap: &KeyFrameSnapshot) -> GridMotionPlan {
    let mut plan = GridMotionPlan::default();
    // 单帧只产生一个移动计划。保留相同修饰下的双轴移动，不把另一次 Shift 引到首个方向键。
    if let Some(m) = snap.arrow_modifiers() {
        let moves = |key| i64::from(snap.press(key) == Some(m));
        plan.extend = m.shift;
        plan.dr = moves(Key::ArrowDown) - moves(Key::ArrowUp);
        plan.dc = moves(Key::ArrowRight) - moves(Key::ArrowLeft);
    }
    if let Some(m) = snap.press(Key::Enter) {
        plan.commit = true;
        plan.dr = if m.shift { -1 } else { 1 };
    }
    if let Some(m) = snap.press(Key::Tab) {
        plan.commit = true;
        plan.dc = if m.shift { -1 } else { 1 };
    }
    if snap.press(Key::F2).is_some_and(|m| !m.shift) {
        plan.start_edit = true;
    }
    if snap.key_pressed(Key::Delete) {
        plan.del_clear = true;
    }
    if snap.key_pressed(Key::Backspace) {
        plan.bksp_edit = true;
    }
    plan
}

/// 空闲网格同帧事件时序判定：返回 `(typed_before_motion, typed_cutoff)`。
/// - 若本帧可键入字符（`Text` / `Ime::Commit` / 非空 `Ime::Preedit`）出现在任意网格移动/提交键
///   （`Enter` / `Tab` / 方向键 / `Delete` / `Backspace` / `F2`）之前，返回 `(true, first_motion_idx)`，
///   由调用方先在当前单元格开启编辑，再把后续按键留给编辑器提交当前格；
/// - 否则返回 `(false, usize::MAX)`，先执行网格移动并消费已处理的按键，再对落点单元格处理后续键入。
pub(crate) fn idle_typed_precedes_motion(events: &[egui::Event]) -> (bool, usize) {
    let mut first_typed_idx = None;
    let mut first_motion_idx = None;
    for (idx, ev) in events.iter().enumerate() {
        if first_typed_idx.is_none()
            && matches!(
                ev,
                egui::Event::Text(t)
                    if !t.is_empty() && !t.chars().next().unwrap().is_control()
            )
        {
            first_typed_idx = Some(idx);
        } else if first_typed_idx.is_none()
            && matches!(
                ev,
                egui::Event::Ime(egui::ImeEvent::Commit(t))
                    if !t.is_empty() && !t.chars().next().unwrap().is_control()
            )
        {
            first_typed_idx = Some(idx);
        } else if first_typed_idx.is_none()
            && matches!(
                ev,
                egui::Event::Ime(egui::ImeEvent::Preedit(t)) if !t.is_empty()
            )
        {
            first_typed_idx = Some(idx);
        }
        if first_motion_idx.is_none()
            && matches!(
                ev,
                egui::Event::Key {
                    key: Key::Enter
                        | Key::Tab
                        | Key::ArrowUp
                        | Key::ArrowDown
                        | Key::ArrowLeft
                        | Key::ArrowRight
                        | Key::Delete
                        | Key::Backspace
                        | Key::F2,
                    pressed: true,
                    ..
                }
            )
        {
            first_motion_idx = Some(idx);
        }
        if first_typed_idx.is_some() && first_motion_idx.is_some() {
            break;
        }
    }
    match (first_typed_idx, first_motion_idx) {
        (Some(ti), Some(mi)) if ti < mi => (true, mi),
        (Some(_), None) => (true, usize::MAX),
        _ => (false, usize::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(key: Key, modifiers: egui::Modifiers, pressed: bool) -> egui::Event {
        egui::Event::Key { key, modifiers, pressed, physical_key: Some(key), repeat: false }
    }

    #[test]
    fn press_modifiers_keep_the_first_down_separate_from_release_and_repress() {
        use egui::Modifiers;
        let _env = crate::test_env::TestEnv::new("key-press-order");
        let ctx = egui::Context::default();
        ctx.input_mut(|input| {
            input.modifiers = Modifiers::COMMAND;
            input.events = vec![
                event(Key::Enter, Modifiers::NONE, true),
                event(Key::Enter, Modifiers::CTRL, false),
                event(Key::Enter, Modifiers::SHIFT, true),
                event(Key::Tab, Modifiers::SHIFT, false),
            ];
            assert_eq!(press_modifiers(input, Key::Enter), Some(Modifiers::NONE));
            assert_eq!(press_modifiers(input, Key::Tab), None);
        });
        let snapshot = KeyFrameSnapshot::from_egui(&ctx);
        assert_eq!(snapshot.modifiers_for(Key::Enter), Modifiers::NONE);
        assert_eq!(snapshot.key_modifiers, [
            (Key::Enter, Modifiers::NONE), (Key::Enter, Modifiers::SHIFT),
        ]);
    }

    #[test]
    fn keytips_pair_only_their_own_text_and_leave_later_typing_intact() {
        use egui::{Event, ImeEvent, Modifiers};
        let _env = crate::test_env::TestEnv::new("keytips-text-ownership");
        let mut input = egui::InputState::default();
        input.modifiers = Modifiers::COMMAND;
        for (key, letter) in [(Key::H, "h"), (Key::F, "F"), (Key::P, "p"), (Key::P, "p")] {
            input.events.extend([
                event(key, Modifiers::NONE, true),
                Event::Text(letter.into()),
                event(key, Modifiers::NONE, false),
            ]);
        }
        let mut state = KeyTipsState { active: true, ..Default::default() };
        for expected in [
            KeyTipsOutcome::SelectTab(1),
            KeyTipsOutcome::Consumed,
            KeyTipsOutcome::TriggerRibbonAction("FormatPainter".into()),
        ] {
            let (press, range) = next_keytip_press(&input).unwrap();
            let outcome = step_keytips(&mut state, &press, || vec![("FP".into(), "FormatPainter".into())]);
            assert_eq!(outcome, expected);
            input.events.drain(range);
        }
        assert!(!state.active);
        assert_eq!(input.events, [
            event(Key::H, Modifiers::NONE, false),
            event(Key::F, Modifiers::NONE, false),
            event(Key::P, Modifiers::NONE, false),
            event(Key::P, Modifiers::NONE, true),
            Event::Text("p".into()),
            event(Key::P, Modifiers::NONE, false),
        ]);
        for separate in [
            Event::Text("x".into()), Event::Text("bb".into()),
            Event::Ime(ImeEvent::Commit("b".into())), Event::Paste("b".into()),
        ] {
            input.events = vec![event(Key::B, Modifiers::NONE, true), separate,
                event(Key::H, Modifiers::NONE, true)];
            let (_, range) = next_keytip_press(&input).unwrap();
            assert_eq!(range, 0..1);
            input.events.drain(range);
            assert!(next_keytip_press(&input).is_none());
        }
    }

    fn snap_key(mods: egui::Modifiers, key: Key) -> KeyFrameSnapshot {
        KeyFrameSnapshot {
            modifiers: mods,
            pressed_keys: vec![key],
            ..KeyFrameSnapshot::default()
        }
    }

    fn snap_events(end: egui::Modifiers, events: Vec<egui::Event>) -> KeyFrameSnapshot {
        let ctx = egui::Context::default();
        ctx.input_mut(|input| {
            input.modifiers = end;
            input.events = events;
        });
        KeyFrameSnapshot::from_egui(&ctx)
    }

    #[test]
    fn delete_fill_and_format_use_only_the_triggering_press() {
        use egui::Modifiers as M;
        let _env = crate::test_env::TestEnv::new("grid-key-modifiers");
        let grid = KeyDispatchContext::default();
        let ctrl = M::CTRL | M::COMMAND;
        for (key, text) in [
            (Key::Minus, "-"), (Key::D, "d"), (Key::R, "r"), (Key::E, "e"),
            (Key::Num9, "9"), (Key::Num0, "0"), (Key::Num5, "5"),
        ] {
            let plain = snap_events(ctrl, vec![
                event(key, M::NONE, true), egui::Event::Text(text.into()), event(key, ctrl, false),
            ]);
            assert_eq!(classify_grid_shortcut(&grid, &plain), GridShortcutIntent::None, "{key:?}");
            assert_eq!(classify_post_keytips(&plain).intent, PostKeyTipsIntent::None, "{key:?}");
        }
        for (key, mods, expected) in [
            (Key::Minus, ctrl, GridShortcutIntent::DeleteCellsOrAxis),
            (Key::Minus, ctrl | M::SHIFT, GridShortcutIntent::ClearBorders),
            (Key::Equals, ctrl | M::SHIFT, GridShortcutIntent::InsertCellsOrAxis),
            (Key::Num9, ctrl, GridShortcutIntent::SetRowsHidden { unhide: false }),
        ] {
            let released = snap_events(M::NONE, vec![event(key, mods, true), event(key, M::NONE, false)]);
            assert_eq!(classify_grid_shortcut(&grid, &released), expected);
        }
        for (key, down) in [(Key::D, true), (Key::R, false)] {
            let released = snap_events(M::NONE, vec![event(key, ctrl, true), event(key, M::NONE, false)]);
            assert_eq!(classify_post_keytips(&released).intent, PostKeyTipsIntent::FillCmd { down });
        }
        let split = snap_events(ctrl | M::SHIFT, vec![
            event(Key::Equals, ctrl, true), event(Key::Equals, M::NONE, false),
            event(Key::Equals, M::SHIFT, true),
        ]);
        assert_eq!(classify_grid_shortcut(&grid, &split), GridShortcutIntent::None);
    }

    #[test]
    fn pre_modal_and_edit_shortcuts_preserve_the_next_press() {
        use egui::Modifiers as M;
        let _env = crate::test_env::TestEnv::new("edit-key-modifiers");
        let grid = KeyDispatchContext::default();
        for (key, action) in [
            (Key::F11, PreModalAction::AddSheet),
            (Key::F10, PreModalAction::OpenCellContextMenu),
            (Key::F2, PreModalAction::OpenNoteEditor),
        ] {
            let plain = snap_events(M::SHIFT, vec![event(key, M::NONE, true)]);
            assert_eq!(classify_pre_modal(&grid, &plain).action, PreModalAction::Continue);
            let released = snap_events(M::NONE, vec![event(key, M::SHIFT, true)]);
            assert_eq!(classify_pre_modal(&grid, &released).action, action);
        }
        let formula = KeyDispatchContext { tabs_len: 2, editing: true, editing_is_formula: true, ..grid };
        let ctrl = M::CTRL | M::COMMAND;
        for (key, mods, expected) in [
            (Key::Tab, ctrl | M::SHIFT, EditKeyIntent::SwitchTabForRef { backwards: true }),
            (Key::E, ctrl, EditKeyIntent::CommitAndFlashFill),
            (Key::Semicolon, ctrl, EditKeyIntent::InsertCurrentDatetime { time: false }),
            (Key::Colon, ctrl, EditKeyIntent::InsertCurrentDatetime { time: true }),
        ] {
            let plain = snap_events(mods, vec![event(key, M::NONE, true)]);
            assert_eq!(classify_editing_key(&formula, &plain), EditKeyIntent::None);
            let mut input = egui::InputState::default();
            let tail = [event(key, M::NONE, false), event(key, M::NONE, true)];
            input.events.push(event(key, mods, true));
            input.events.extend(tail.iter().cloned());
            let snap = snap_events(M::NONE, input.events.clone());
            assert_eq!(classify_editing_key(&formula, &snap), expected);
            assert!(snap.consume_press(&mut input, key));
            assert!(!snap.consume_press(&mut input, key));
            assert_eq!(input.events, tail);
        }
    }

    #[test]
    fn clipboard_and_navigation_separate_key_events_from_frame_modifiers() {
        use egui::{Event, Modifiers as M};
        let _env = crate::test_env::TestEnv::new("clipboard-key-modifiers");
        let ctrl = M::CTRL | M::COMMAND;
        for (key, native, expected) in [
            (Key::C, Event::Copy, PostKeyTipsIntent::Copy),
            (Key::X, Event::Cut, PostKeyTipsIntent::Cut),
            (Key::V, Event::Paste("12".into()), PostKeyTipsIntent::Paste { values_only: false }),
        ] {
            let plain = snap_events(ctrl, vec![event(key, M::NONE, true)]);
            assert_eq!(classify_post_keytips(&plain).intent, PostKeyTipsIntent::None);
            let released = snap_events(M::NONE, vec![event(key, ctrl, true)]);
            assert_eq!(classify_post_keytips(&released).intent, expected);
            assert_eq!(classify_post_keytips(&snap_events(M::NONE, vec![native])).intent, expected);
        }
        let paste = snap_events(M::NONE, vec![event(Key::V, ctrl | M::SHIFT, true), Event::Paste("12".into())]);
        assert_eq!(classify_post_keytips(&paste).intent, PostKeyTipsIntent::Paste { values_only: true });
        let special = snap_events(M::NONE, vec![event(Key::V, ctrl | M::ALT, true)]);
        assert_eq!(classify_post_keytips(&special).intent, PostKeyTipsIntent::OpenPasteSpecial);

        let page = snap_events(ctrl | M::SHIFT, vec![event(Key::PageDown, M::NONE, true)]);
        assert_eq!(classify_post_keytips(&page).intent, PostKeyTipsIntent::PageMove { down: true, extend: false });
        let mixed = snap_events(ctrl | M::SHIFT, vec![
            event(Key::ArrowLeft, M::NONE, true), event(Key::ArrowUp, ctrl | M::SHIFT, true),
        ]);
        assert_eq!(classify_post_keytips(&mixed).intent, PostKeyTipsIntent::None);
        let motion = classify_grid_motion(&mixed);
        assert_eq!((motion.dr, motion.dc, motion.extend), (0, -1, false));
        let reverse = snap_events(M::NONE, vec![event(Key::Tab, M::SHIFT, true)]);
        assert_eq!(classify_grid_motion(&reverse).dc, -1);
    }

    #[test]
    fn pre_modal_classifies_global_keys_and_tab_focus_surrender() {
        let base = KeyDispatchContext::default();

        // Ctrl+F1 toggles ribbon without returning early
        let d = classify_pre_modal(&base, &snap_key(egui::Modifiers::COMMAND, Key::F1));
        assert!(d.toggle_ribbon_collapsed);
        assert_eq!(d.action, PreModalAction::Continue);

        // F4 in edit vs idle
        let edit_ctx = KeyDispatchContext {
            editing: true,
            ..base
        };
        assert_eq!(
            classify_pre_modal(&edit_ctx, &snap_key(egui::Modifiers::NONE, Key::F4)).action,
            PreModalAction::EditF4
        );
        assert_eq!(
            classify_pre_modal(&base, &snap_key(egui::Modifiers::NONE, Key::F4)).action,
            PreModalAction::RepeatLastAction
        );

        // F3 / Shift+F3 blocked when AI or palette is open
        assert_eq!(
            classify_pre_modal(&base, &snap_key(egui::Modifiers::SHIFT, Key::F3)).action,
            PreModalAction::FindNext { backwards: true }
        );
        let ai_ctx = KeyDispatchContext {
            ai_open: true,
            ..base
        };
        assert_eq!(
            classify_pre_modal(&ai_ctx, &snap_key(egui::Modifiers::NONE, Key::F3)).action,
            PreModalAction::Continue
        );

        // Escape priority: active drag > painter/merge pending > clip/extra_sel
        let all_esc = KeyDispatchContext {
            has_active_drag: true,
            has_painter_or_merge_pending: true,
            has_clip: true,
            ..base
        };
        assert_eq!(
            classify_pre_modal(&all_esc, &snap_key(egui::Modifiers::NONE, Key::Escape)).action,
            PreModalAction::CancelActiveDrag
        );
        let painter_esc = KeyDispatchContext {
            has_painter_or_merge_pending: true,
            has_clip: true,
            ..base
        };
        assert_eq!(
            classify_pre_modal(&painter_esc, &snap_key(egui::Modifiers::NONE, Key::Escape)).action,
            PreModalAction::CancelPainterOrMergePending
        );

        // Focused widget: Tab surrenders focus when no modal/find/palette/ai; other keys yield
        let focused_ctx = KeyDispatchContext {
            wants_keyboard_input: true,
            ..base
        };
        assert_eq!(
            classify_pre_modal(&focused_ctx, &snap_key(egui::Modifiers::NONE, Key::Tab)).action,
            PreModalAction::SurrenderFocusForGridTab
        );
        assert_eq!(
            classify_pre_modal(&focused_ctx, &snap_key(egui::Modifiers::NONE, Key::Enter)).action,
            PreModalAction::YieldToFocusedWidget
        );
        let focused_find = KeyDispatchContext {
            wants_keyboard_input: true,
            find_open: true,
            ..base
        };
        assert_eq!(
            classify_pre_modal(&focused_find, &snap_key(egui::Modifiers::NONE, Key::Tab)).action,
            PreModalAction::YieldToFocusedWidget
        );
        for filter_ctx in [
            KeyDispatchContext {
                wants_keyboard_input: true,
                filter_popup_open: true,
                ..base
            },
            KeyDispatchContext {
                wants_keyboard_input: true,
                pivot_grid_filter_open: true,
                ..base
            },
        ] {
            assert_eq!(
                classify_pre_modal(&filter_ctx, &snap_key(egui::Modifiers::NONE, Key::Tab)).action,
                PreModalAction::YieldToFocusedWidget
            );
        }
    }

    #[test]
    fn editing_and_modal_classifiers_respect_formula_and_modal_flags() {
        let formula_ctx = KeyDispatchContext {
            editing: true,
            editing_is_formula: true,
            tabs_len: 2,
            ..KeyDispatchContext::default()
        };
        assert_eq!(
            classify_editing_key(
                &formula_ctx,
                &snap_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::Tab)
            ),
            EditKeyIntent::SwitchTabForRef { backwards: true }
        );
        assert_eq!(
            classify_editing_key(&formula_ctx, &snap_key(egui::Modifiers::COMMAND, Key::E)),
            EditKeyIntent::CommitAndFlashFill
        );
        let plain_ctx = KeyDispatchContext {
            editing: true,
            editing_is_formula: false,
            tabs_len: 2,
            ..KeyDispatchContext::default()
        };
        assert_eq!(
            classify_editing_key(&plain_ctx, &snap_key(egui::Modifiers::COMMAND, Key::Tab)),
            EditKeyIntent::None
        );

        assert!(!is_modal_blocked(&KeyDispatchContext::default()));
        assert!(is_modal_blocked(&KeyDispatchContext {
            fmt_dlg: true,
            ..KeyDispatchContext::default()
        }));
        assert!(is_modal_blocked(&KeyDispatchContext {
            filter_popup_open: true,
            ..KeyDispatchContext::default()
        }));
        assert!(is_modal_blocked(&KeyDispatchContext {
            pivot_grid_filter_open: true,
            ..KeyDispatchContext::default()
        }));
    }

    #[test]
    fn grid_shortcuts_match_excel_priority_and_number_formats() {
        let ctx = KeyDispatchContext {
            tabs_len: 3,
            has_tb_sel: true,
            ..KeyDispatchContext::default()
        };
        let cmd_shift = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;

        assert_eq!(
            classify_grid_shortcut(&ctx, &snap_key(cmd_shift, Key::Minus)),
            GridShortcutIntent::ClearBorders
        );
        assert_eq!(
            classify_grid_shortcut(&ctx, &snap_key(egui::Modifiers::COMMAND, Key::Minus)),
            GridShortcutIntent::DeleteCellsOrAxis
        );
        assert_eq!(
            classify_grid_shortcut(&ctx, &snap_key(cmd_shift, Key::Equals)),
            GridShortcutIntent::InsertCellsOrAxis
        );
        assert_eq!(
            classify_grid_shortcut(&ctx, &snap_key(egui::Modifiers::ALT, Key::Semicolon)),
            GridShortcutIntent::SelectVisibleCells
        );
        assert_eq!(
            classify_grid_shortcut(
                &ctx,
                &snap_key(egui::Modifiers::ALT | egui::Modifiers::COMMAND, Key::F5)
            ),
            GridShortcutIntent::PivotRefresh { all: true }
        );
        assert_eq!(
            classify_grid_shortcut(
                &ctx,
                &snap_key(egui::Modifiers::SHIFT | egui::Modifiers::ALT, Key::ArrowRight)
            ),
            GridShortcutIntent::OutlineGroup { group: true }
        );
        assert_eq!(
            classify_grid_shortcut(&ctx, &snap_key(cmd_shift, Key::Num5)),
            GridShortcutIntent::ApplyNumberFormat {
                format: "0%",
                label: "百分比格式 (0%)",
            }
        );
        assert_eq!(
            classify_grid_shortcut(&ctx, &snap_key(egui::Modifiers::NONE, Key::Delete)),
            GridShortcutIntent::DeleteSelectedTextbox
        );
    }

    #[test]
    fn keytips_state_machine_handles_alt_tabs_prefixes_backspace_and_esc() {
        let mut st = KeyTipsState::default();
        let actions = vec![
            ("FP".to_string(), "FormatPainter".to_string()),
            ("B".to_string(), "BordersAll".to_string()),
        ];

        // 1. Bare Alt key-down stays inactive; bare Alt key-up activates tab-level KeyTips
        let alt_snap = KeyFrameSnapshot {
            modifiers: egui::Modifiers::ALT,
            ..KeyFrameSnapshot::default()
        };
        assert_eq!(step_keytips(&mut st, &alt_snap, || actions.clone()), KeyTipsOutcome::Continue);
        assert!(!st.active, "KeyTips must not activate on Alt key-down before release");
        let rel_snap = KeyFrameSnapshot::default();
        assert_eq!(step_keytips(&mut st, &rel_snap, || actions.clone()), KeyTipsOutcome::Continue);
        assert!(st.active);
        assert_eq!(st.tab, None);

        // 2. Press 'H' -> selects Home tab (1)
        let h_snap = snap_key(egui::Modifiers::NONE, Key::H);
        assert_eq!(
            step_keytips(&mut st, &h_snap, || actions.clone()),
            KeyTipsOutcome::SelectTab(1)
        );
        assert_eq!(st.tab, Some(1));

        // 3. Press 'F' -> narrows prefix to "F"
        let f_snap = snap_key(egui::Modifiers::NONE, Key::F);
        assert_eq!(
            step_keytips(&mut st, &f_snap, || actions.clone()),
            KeyTipsOutcome::Consumed
        );
        assert_eq!(st.prefix, "F");

        // 4. Backspace pops prefix back to empty
        let bs_snap = snap_key(egui::Modifiers::NONE, Key::Backspace);
        assert_eq!(
            step_keytips(&mut st, &bs_snap, || actions.clone()),
            KeyTipsOutcome::Consumed
        );
        assert!(st.prefix.is_empty());

        // 5. Type 'F' then 'P' -> triggers FormatPainter and resets KeyTips
        assert_eq!(
            step_keytips(&mut st, &f_snap, || actions.clone()),
            KeyTipsOutcome::Consumed
        );
        let p_snap = snap_key(egui::Modifiers::NONE, Key::P);
        assert_eq!(
            step_keytips(&mut st, &p_snap, || actions.clone()),
            KeyTipsOutcome::TriggerRibbonAction("FormatPainter".to_string())
        );
        assert!(!st.active);
        assert_eq!(st.tab, None);
        assert!(st.prefix.is_empty());

        // 6. Esc unwinds prefix -> tab -> closed
        st = KeyTipsState {
            active: true,
            tab: Some(1),
            prefix: "F".to_string(),
            alt_down: false,
            alt_chord_used: false,
        };
        let esc = snap_key(egui::Modifiers::NONE, Key::Escape);
        assert_eq!(step_keytips(&mut st, &esc, || actions.clone()), KeyTipsOutcome::Continue);
        assert!(st.prefix.is_empty() && st.tab == Some(1) && st.active);
        assert_eq!(step_keytips(&mut st, &esc, || actions.clone()), KeyTipsOutcome::Continue);
        assert!(st.tab.is_none() && st.active);
        assert_eq!(step_keytips(&mut st, &esc, || actions.clone()), KeyTipsOutcome::Continue);
        assert!(!st.active);

        // 7. Filter rewrites B/BorderBottom -> BordersAll and deduplicates
        let filtered = filter_keytip_actions(
            vec![
                ("b".into(), "BorderBottom".into(), "id_border".into()),
                ("B".into(), "Bold".into(), "id_bold".into()),
                ("x".into(), "HiddenCmd".into(), "id_hidden".into()),
            ],
            |id| id != "id_hidden",
        );
        assert_eq!(filtered, vec![("B".to_string(), "BordersAll".to_string())]);
    }

    #[test]
    fn post_keytips_and_grid_motion_classify_navigation_and_editing_keys() {
        let d_formula = classify_post_keytips(&snap_key(egui::Modifiers::COMMAND, Key::Backtick));
        assert!(d_formula.toggle_show_formulas);
        assert_eq!(d_formula.intent, PostKeyTipsIntent::None);

        let d_paste_v = classify_post_keytips(&snap_key(
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            Key::V,
        ));
        assert_eq!(
            d_paste_v.intent,
            PostKeyTipsIntent::Paste { values_only: true }
        );

        let d_edge = classify_post_keytips(&snap_key(
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            Key::ArrowDown,
        ));
        assert_eq!(
            d_edge.intent,
            PostKeyTipsIntent::JumpDataEdge {
                dr: 1,
                dc: 0,
                extend: true,
            }
        );

        let m_shift_enter = classify_grid_motion(&snap_key(egui::Modifiers::SHIFT, Key::Enter));
        assert!(m_shift_enter.commit);
        assert_eq!(m_shift_enter.dr, -1);
        assert_eq!(m_shift_enter.dc, 0);

        let m_f2 = classify_grid_motion(&snap_key(egui::Modifiers::NONE, Key::F2));
        assert!(m_f2.start_edit);
        let m_shift_f2 = classify_grid_motion(&snap_key(egui::Modifiers::SHIFT, Key::F2));
        assert!(!m_shift_f2.start_edit);
    }

    #[test]
    fn ctrl_shift_a_does_not_toggle_ai_while_editing_cell_or_formula() {
        let cmd_shift = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
        let snap = snap_key(cmd_shift, Key::A);

        let idle_ctx = KeyDispatchContext::default();
        assert!(is_toggle_ai_shortcut(&idle_ctx, &snap));
        assert_eq!(
            classify_pre_modal(&idle_ctx, &snap).action,
            PreModalAction::ToggleAiAssistant
        );

        let plain_edit = KeyDispatchContext {
            editing: true,
            ..KeyDispatchContext::default()
        };
        assert!(!is_toggle_ai_shortcut(&plain_edit, &snap));
        assert_eq!(
            classify_pre_modal(&plain_edit, &snap).action,
            PreModalAction::Continue
        );

        let formula_edit = KeyDispatchContext {
            editing: true,
            editing_is_formula: true,
            ..KeyDispatchContext::default()
        };
        assert!(!is_toggle_ai_shortcut(&formula_edit, &snap));
        assert_eq!(
            classify_pre_modal(&formula_edit, &snap).action,
            PreModalAction::Continue
        );

        let modal_ctx = KeyDispatchContext {
            dialog_modal: true,
            ..KeyDispatchContext::default()
        };
        assert!(!is_toggle_ai_shortcut(&modal_ctx, &snap));
    }

    #[test]
    fn f7_opens_proof_only_when_unmodified_and_idle() {
        let f7 = snap_key(egui::Modifiers::NONE, Key::F7);
        assert_eq!(
            classify_pre_modal(&KeyDispatchContext::default(), &f7).action,
            PreModalAction::OpenProof
        );
        let editing = KeyDispatchContext {
            editing: true,
            ..KeyDispatchContext::default()
        };
        assert_eq!(
            classify_pre_modal(&editing, &f7).action,
            PreModalAction::Continue
        );
        let modal = KeyDispatchContext {
            dialog_modal: true,
            ..KeyDispatchContext::default()
        };
        assert_eq!(
            classify_pre_modal(&modal, &f7).action,
            PreModalAction::Continue
        );
        let shift_f7 = snap_key(egui::Modifiers::SHIFT, Key::F7);
        assert_eq!(
            classify_pre_modal(&KeyDispatchContext::default(), &shift_f7).action,
            PreModalAction::Continue
        );
    }

    #[test]
    fn idle_typed_precedes_motion_orders_text_and_motion_keys() {
        let press = |key: Key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(
            idle_typed_precedes_motion(&[
                press(Key::Num1),
                egui::Event::Text("1".into()),
                press(Key::Enter),
            ]),
            (true, 2)
        );
        assert_eq!(
            idle_typed_precedes_motion(&[
                press(Key::Enter),
                press(Key::Num1),
                egui::Event::Text("1".into()),
            ]),
            (false, usize::MAX)
        );
        assert_eq!(
            idle_typed_precedes_motion(&[
                egui::Event::Ime(egui::ImeEvent::Commit("财务".into())),
            ]),
            (true, usize::MAX)
        );
        assert_eq!(
            idle_typed_precedes_motion(&[
                egui::Event::Ime(egui::ImeEvent::Preedit("ni".into())),
                press(Key::ArrowDown),
            ]),
            (true, 1)
        );
        assert_eq!(
            idle_typed_precedes_motion(&[press(Key::Enter)]),
            (false, usize::MAX)
        );
    }

    #[test]
    fn post_keytips_uses_event_modifiers_and_ctrl_flag_for_jump_data_edge() {
        let ctx = egui::Context::default();
        let ctrl_shift = egui::Modifiers::CTRL | egui::Modifiers::SHIFT;

        let capture = |events: Vec<egui::Event>, frame_mods: egui::Modifiers| -> KeyFrameSnapshot {
            let mut snap = KeyFrameSnapshot::default();
            let _ = ctx.run(
                egui::RawInput {
                    modifiers: frame_mods,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    snap = KeyFrameSnapshot::from_egui(ctx);
                },
            );
            snap
        };

        // 1) Event-level CTRL|SHIFT survives even when frame-end InputState.modifiers is NONE.
        let snap_up = capture(
            vec![egui::Event::Key {
                key: Key::ArrowUp,
                physical_key: Some(Key::ArrowUp),
                pressed: true,
                repeat: false,
                modifiers: ctrl_shift,
            }],
            egui::Modifiers::NONE,
        );
        assert_eq!(
            classify_post_keytips(&snap_up).intent,
            PostKeyTipsIntent::JumpDataEdge {
                dr: -1,
                dc: 0,
                extend: true,
            }
        );

        // 2) Held repeat Ctrl+Shift+ArrowUp also classifies as JumpDataEdge.
        let snap_repeat = capture(
            vec![egui::Event::Key {
                key: Key::ArrowUp,
                physical_key: Some(Key::ArrowUp),
                pressed: true,
                repeat: true,
                modifiers: ctrl_shift,
            }],
            egui::Modifiers::NONE,
        );
        assert_eq!(
            classify_post_keytips(&snap_repeat).intent,
            PostKeyTipsIntent::JumpDataEdge {
                dr: -1,
                dc: 0,
                extend: true,
            }
        );

        // 3) Event-level CTRL|SHIFT on Home classifies as JumpUsedCorner { home: true, extend: true }.
        let snap_home = capture(
            vec![egui::Event::Key {
                key: Key::Home,
                physical_key: Some(Key::Home),
                pressed: true,
                repeat: false,
                modifiers: ctrl_shift,
            }],
            egui::Modifiers::NONE,
        );
        assert_eq!(
            classify_post_keytips(&snap_home).intent,
            PostKeyTipsIntent::JumpUsedCorner {
                home: true,
                extend: true,
            }
        );

        // 4) Event-level SHIFT on ArrowUp still extends selection in classify_grid_motion.
        let snap_shift = capture(
            vec![egui::Event::Key {
                key: Key::ArrowUp,
                physical_key: Some(Key::ArrowUp),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::SHIFT,
            }],
            egui::Modifiers::NONE,
        );
        let motion = classify_grid_motion(&snap_shift);
        assert_eq!((motion.dr, motion.dc, motion.extend), (-1, 0, true));
    }
}
