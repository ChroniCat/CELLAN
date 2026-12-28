//! 应用级命令表（UI-02.3）。
//!
//! 功能区的按钮、开始页上的入口、菜单项和快捷键都从这里取同一份定义：
//!
//! - `action`：与 ribbon XML 的 `onAction` 同名，点击与按键走同一个执行函数；
//! - `key`/`shift`：快捷键（唯一登记处，避免帮助文字与实际按键不符）；
//! - `enabled`/`disabled_hint`：唯一的可用性谓词，按钮灰掉的同时快捷键也失效；
//! - `tip`：tooltip 文本，自动带上快捷键。
//!
//! # 键盘优先级
//!
//! 应用级快捷键按 [`Layer`] 分层，高优先级层先消费：
//!
//! 1. `Dialog`：`ui_kit::window` 画的模态对话框。键盘属于它，应用级命令一律不执行
//!    （否则会在对话框背后换掉文档或再弹一个文件对话框）。
//! 2. `CellEdit`：单元格编辑中。文档/外壳类命令先提交有效编辑再执行（与 Excel
//!    「先落编辑再执行命令」一致，草稿不会因为一个快捷键消失）；撤销/重做让给
//!    编辑框自己（TextEdit 的文本撤销）。
//! 3. `Start`：开始页，没有打开的文档。只有新建/打开可用，保存/打印不可用。
//! 4. `Grid`：网格空闲，全部按 `enabled` 执行。
//!
//! 非模态文本框（名称框、查找框、对话框之外的 TextEdit）不算一层：egui 的 TextEdit
//! 只消费文本键与方向键，Ctrl 组合键本来就归应用，这与 Excel 一致。

use eframe::egui;

use crate::SheetApp;

/// 键盘焦点层级（见模块文档的优先级说明）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layer {
    /// 开始页：没有打开的文档
    Start,
    /// `ui_kit::window` 模态对话框
    Dialog,
    /// 单元格内编辑中
    CellEdit,
    /// 网格空闲
    Grid,
}

pub struct Command {
    /// 与 ribbon XML 的 onAction 同名
    pub action: &'static str,
    /// 菜单/提示里的中文名
    pub label: &'static str,
    pub key: egui::Key,
    /// 是否要求 Shift（Ctrl+Shift+S 与 Ctrl+S 靠这个区分）
    pub shift: bool,
    /// 开始页是否可用
    pub on_start: bool,
    /// 单元格编辑中是否可用：可用的会先提交草稿再执行
    pub in_cell_edit: bool,
    /// 可用性谓词：按钮与快捷键共用
    pub enabled: fn(&SheetApp) -> bool,
}

impl Command {
    /// "Ctrl+S" / "Ctrl+Shift+S"
    pub fn shortcut(&self) -> String {
        if self.shift {
            format!("Ctrl+Shift+{:?}", self.key)
        } else {
            format!("Ctrl+{:?}", self.key)
        }
    }

    /// 带快捷键的 tooltip 首行，例如 "保存 (Ctrl+S)"
    pub fn tip(&self) -> String {
        format!("{} ({})", crate::i18n::tr(self.label), self.shortcut())
    }
}

// ---------------------------------------------------------------- 谓词

fn can_save(app: &SheetApp) -> bool {
    !app.workspace.show_start && app.tasks.open_rx.is_none()
}

fn can_shell(app: &SheetApp) -> bool {
    app.tasks.saving.is_none()
}

fn can_print(app: &SheetApp) -> bool {
    !app.workspace.show_start
}

fn can_undo(app: &SheetApp) -> bool {
    app.undo.can_undo()
}

fn can_redo(app: &SheetApp) -> bool {
    app.undo.can_redo()
}

/// 唯一命令表。新增快捷键必须登记在这里，`handle_command_keys` 只认这张表。
pub const COMMANDS: &[Command] = &[
    Command {
        action: "FileSave",
        label: "保存",
        key: egui::Key::S,
        shift: false,
        on_start: false,
        in_cell_edit: true,
        enabled: can_save,
    },
    Command {
        action: "FileSaveAs",
        label: "另存为",
        key: egui::Key::S,
        shift: true,
        on_start: false,
        in_cell_edit: true,
        enabled: |app| can_save(app) && app.tasks.saving.is_none(),
    },
    Command {
        action: "FileOpen",
        label: "打开",
        key: egui::Key::O,
        shift: false,
        on_start: true,
        in_cell_edit: true,
        enabled: can_shell,
    },
    Command {
        action: "NewTab",
        label: "新建",
        key: egui::Key::N,
        shift: false,
        on_start: true,
        in_cell_edit: true,
        enabled: can_shell,
    },
    Command {
        action: "CloseTab",
        label: "关闭工作簿",
        key: egui::Key::W,
        shift: false,
        on_start: false,
        in_cell_edit: true,
        enabled: |app| !app.workspace.show_start,
    },
    Command {
        action: "ReopenClosedTab",
        label: "重新打开关闭的标签页",
        key: egui::Key::T,
        shift: true,
        on_start: true,
        in_cell_edit: false,
        enabled: |app| can_shell(app) && !app.workspace.recently_closed_tabs.is_empty(),
    },
    Command {
        action: "PrintPreview",
        label: "打印预览",
        key: egui::Key::P,
        shift: false,
        on_start: false,
        in_cell_edit: true,
        enabled: can_print,
    },
    Command {
        action: "Undo",
        label: "撤销",
        key: egui::Key::Z,
        shift: false,
        on_start: false,
        in_cell_edit: false,
        enabled: can_undo,
    },
    Command {
        action: "Redo",
        label: "重做",
        key: egui::Key::Y,
        shift: false,
        on_start: false,
        in_cell_edit: false,
        enabled: can_redo,
    },
];

/// 按 action 名查表。
pub fn by_action(action: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.action == action)
}

/// 按下时就确定命令，不能用帧末的 Ctrl 把先前键入的普通 Y 变成重做。
fn command_press(input: &egui::InputState) -> Option<(usize, &'static Command)> {
    crate::key_dispatch::key_presses(input).find_map(|(index, key, modifiers)| {
        let cmd = if key == egui::Key::F12 && modifiers == egui::Modifiers::NONE {
            by_action("FileSaveAs")
        } else if crate::key_dispatch::KeyFrameSnapshot::has_ctrl(modifiers) && !modifiers.alt {
            COMMANDS.iter().find(|cmd| cmd.key == key && cmd.shift == modifiers.shift)
        } else {
            None
        };
        cmd.map(|cmd| (index, cmd))
    })
}

/// 统一查询 Ribbon / 命令面板 `action` 对应的已实装快捷键文案。
/// 优先取 `COMMANDS`（应用级命令），其余与 `key_dispatch` / `main::handle_keys` 一一对应，
/// 严禁登记未实际接入的快捷键。
pub fn shortcut_for_action(action: &str) -> Option<String> {
    if let Some(cmd) = by_action(action) {
        return Some(cmd.shortcut());
    }
    let s = match action {
        "Copy" => "Ctrl+C",
        "Cut" => "Ctrl+X",
        "Paste" => "Ctrl+V",
        "PasteValues" => "Ctrl+Shift+V",
        "PasteSpecial" => "Ctrl+Alt+V",
        "Bold" => "Ctrl+B",
        "Italic" => "Ctrl+I",
        "Underline" => "Ctrl+U",
        "StrikeThrough" => "Ctrl+5",
        "BorderNone" => "Ctrl+Shift+-",
        "BorderOuter" => "Ctrl+Shift+7",
        "PercentStyle" => "Ctrl+Shift+5",
        "FormatCellsDialog" => "Ctrl+1",
        "InsertSheet" => "Shift+F11",
        "HideRows" => "Ctrl+9",
        "UnhideRows" => "Ctrl+Shift+9",
        "HideCols" => "Ctrl+0",
        "UnhideCols" => "Ctrl+Shift+0",
        "AutoSum" => "Alt+=",
        "FillDown" => "Ctrl+D",
        "FillRight" => "Ctrl+R",
        "FlashFill" => "Ctrl+E",
        "InsertToday" => "Ctrl+;",
        "InsertNow" => "Ctrl+Shift+;",
        "ClearValues" => "Delete",
        "Filter" => "Ctrl+Shift+L",
        "FindOpen" => "Ctrl+F",
        "ReplaceOpen" => "Ctrl+H",
        "GotoOpen" => "Ctrl+G",
        "SelectVisibleCells" => "Alt+;",
        "Hyperlink" => "Ctrl+K",
        "InsertTable" => "Ctrl+T",
        "InsertComment" | "NewComment" => "Shift+F2",
        "RefreshPivot" | "PivotRefresh" => "Alt+F5",
        "PivotRefreshAll" => "Ctrl+Alt+F5",
        "ShowFormulas" => "Ctrl+`",
        "CalculateNow" => "F9",
        "CalculateSheet" => "Shift+F9",
        "Spelling" => "F7",
        "GroupSelection" | "PivotGroupSelection" => "Shift+Alt+→",
        "UngroupSelection" | "PivotUngroup" => "Shift+Alt+←",
        _ => return None,
    };
    Some(s.to_string())
}

/// 功能区控件 id → 命令 action。多数控件 id 与 action 同名，
/// 只有打印预览一个动作挂了三个位置的按钮。
pub fn action_for_ctl(id: &str) -> &str {
    match id {
        "FilePrintPreview" | "PagePrintPreview" | "ViewPrintPreview" => "PrintPreview",
        _ => id,
    }
}

impl SheetApp {
    /// 当前键盘层级，优先级见模块文档。
    pub fn key_layer(&self, ctx: &egui::Context) -> Layer {
        let shown = crate::ui_kit::take_dialog_shown(ctx);
        if self.chrome.palette_open
            || self.dialogs.collab_chart_app.options_dlg_open
            || crate::ui_kit::is_dialog_blocking(ctx)
            || (shown && ctx.wants_keyboard_input())
            || (self.workspace.show_start && crate::doc_io::tabs::recent_rename::is_open(ctx))
        {
            return Layer::Dialog;
        }
        if self.workspace.show_start {
            return Layer::Start;
        }
        if self.editing.is_some() {
            return Layer::CellEdit;
        }
        Layer::Grid
    }

    /// 这一层是否允许执行该命令。
    pub fn command_allowed(&self, cmd: &Command, layer: Layer) -> bool {
        match layer {
            Layer::Start => cmd.on_start,
            Layer::Dialog => false,
            Layer::CellEdit => cmd.in_cell_edit,
            Layer::Grid => true,
        }
    }

    /// Command search must not edit a workbook behind the start page.
    pub(crate) fn palette_action_allowed(&self, action: &str) -> bool {
        !self.workspace.show_start || by_action(action_for_ctl(action))
            .is_some_and(|command| self.command_allowed(command, Layer::Start))
    }

    /// 命令此刻是否可用（功能区按钮与快捷键共用这一个判断）。
    pub fn command_enabled(&self, action: &str) -> bool {
        by_action(action).is_some_and(|c| (c.enabled)(self))
    }

    /// 不可用的原因，用于 tooltip 与状态栏；可用时返回 None。
    pub fn disabled_hint(&self, action: &str) -> Option<&'static str> {
        if self.command_enabled(action) {
            return None;
        }
        match action {
            "FileSaveAs" if self.tasks.saving.is_some() => {
                Some(crate::i18n::pick("正在保存，完成后再试", "Saving in progress; please wait"))
            }
            "FileSave" | "FileSaveAs" if self.tasks.open_rx.is_some() => {
                Some(crate::i18n::pick("正在加载，完成后再试", "Loading workbook; please wait"))
            }
            "FileSave" | "FileSaveAs" | "CloseTab" | "PrintPreview" if self.workspace.show_start => {
                Some(crate::i18n::pick("先打开一个工作簿", "Open a workbook first"))
            }
            "Undo" => Some(crate::i18n::pick("没有可撤销的操作", "Nothing to undo")),
            "Redo" => Some(crate::i18n::pick("没有可重做的操作", "Nothing to redo")),
            _ => None,
        }
    }

    /// 执行一个登记过的命令；功能区、开始页、菜单与快捷键都走这里。
    /// 返回 false 表示不是登记命令（或此刻不可用），调用方可继续原有分支。
    pub fn command_exec(&mut self, action: &str, ctx: &egui::Context) -> bool {
        let Some(cmd) = by_action(action) else {
            return false;
        };
        if !(cmd.enabled)(self) {
            if let Some(hint) = self.disabled_hint(action) {
                self.status = hint.into();
            }
            return true;
        }
        // 关闭标签由 request_close_tab 按文档归属处理草稿，和点关闭按钮共用输入法和校验守卫。
        if cmd.in_cell_edit && action != "CloseTab" {
            if self.editor.dv_alert.is_some() || self.editing.as_ref().is_some_and(|ed| ed.ime_composing) {
                return true;
            }
            self.commit_edit(None);
            if self.editing.is_some() || self.editor.dv_alert.is_some() {
                return true;
            }
        }
        match action {
            "FileSave" => self.save(false),
            "FileSaveAs" => self.save(true),
            "FileOpen" => self.open_dialog(),
            "NewTab" => self.new_document(),
            "CloseTab" => {
                let idx = self.workspace.active_tab;
                self.request_close_tab(idx);
            }
            "ReopenClosedTab" => {
                self.reopen_last_closed_tab();
            }
            "PrintPreview" => {
                self.dialogs.page_setup.preview_page = 0;
                self.dialogs.page_setup.print_preview = true;
            }
            "Undo" => self.do_undo(false),
            "Redo" => self.do_undo(true),
            _ => return false,
        }
        let _ = ctx;
        true
    }

    /// 应用级快捷键分发（开始页也调用；网格层继续走 `handle_keys`）。
    /// 返回 true 表示这一帧的按键已被命令表消费。
    pub fn handle_command_keys(&mut self, ctx: &egui::Context) -> bool {
        let layer = self.key_layer(ctx);
        let Some((index, cmd)) = ctx.input(command_press) else {
            return false;
        };
        if !self.command_allowed(cmd, layer) {
            return true;
        }
        if cmd.action == "CloseTab" && Self::incoming_cell_text(ctx) {
            // Keep the first text/composition for the editor. Remove only this Ctrl+W.
            ctx.input_mut(|i| i.events.remove(index));
            return false;
        }
        if layer == Layer::Grid
            && ctx.wants_keyboard_input()
            && matches!(cmd.action, "Undo" | "Redo")
        {
            return false;
        }
        if cmd.action == "Redo"
            && layer == Layer::Grid
            && !self.undo.can_redo()
            && self.editor.last_repeat_action.is_some()
        {
            self.repeat_last_action(ctx);
            return true;
        }
        self.command_exec(cmd.action, ctx);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers};

    #[test]
    fn command_press_matches_the_trigger_not_the_frame_or_a_different_press() {
        let _env = crate::test_env::TestEnv::new("command-press-modifiers");
        let key_event = |key, modifiers, pressed| Event::Key {
            key, modifiers, pressed, repeat: false, physical_key: Some(key),
        };
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let hit = |input: &egui::InputState| command_press(input).map(|(i, cmd)| (i, cmd.action));
        let mut input = egui::InputState::default();
        for (key, action) in [
            (Key::Y, "Redo"), (Key::Z, "Undo"), (Key::S, "FileSave"),
            (Key::N, "NewTab"), (Key::W, "CloseTab"),
        ] {
            input.modifiers = ctrl;
            input.events = vec![
                key_event(key, Modifiers::NONE, true),
                key_event(key, ctrl, false),
            ];
            assert_eq!(hit(&input), None, "{key:?}");
            input.modifiers = Modifiers::NONE;
            input.events.push(key_event(key, ctrl, true));
            assert_eq!(hit(&input), Some((2, action)));
        }
        // Ctrl 和 Shift 分属两次 T，不应拼成 Ctrl+Shift+T。
        input.events = vec![key_event(Key::T, ctrl, true), key_event(Key::T, Modifiers::SHIFT, true)];
        assert_eq!(hit(&input), None);
        // 两次 S 均有效时按事件顺序执行第一条，不按命令表顺序优先普通保存。
        input.events = vec![
            key_event(Key::S, ctrl | Modifiers::SHIFT, true),
            key_event(Key::S, ctrl, true),
        ];
        assert_eq!(hit(&input), Some((0, "FileSaveAs")));
        input.events = vec![
            key_event(Key::Y, ctrl | Modifiers::ALT, true),
            key_event(Key::F12, Modifiers::NONE, true),
        ];
        assert_eq!(hit(&input), Some((1, "FileSaveAs")));
    }

    #[test]
    fn ctrl_w_released_before_frame_end_preserves_composition_and_skips_word_delete() {
        let _env = crate::test_env::TestEnv::new("command-ctrl-w-release");
        let ctx = egui::Context::default();
        let mut edit = crate::EditState::new("12".into());
        edit.spot = crate::EditSpot::FormulaBar;
        let w = |modifiers, pressed| Event::Key {
            key: Key::W, modifiers, pressed, repeat: false, physical_key: Some(Key::W),
        };
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let send = |events| ctx.input_mut(|i| {
            i.modifiers = Modifiers::NONE;
            i.events = events;
        });
        send(vec![Event::Ime(egui::ImeEvent::Preedit("ni".into()))]);
        assert!(edit.guard_ime_keys(&ctx) && edit.ime_composing);
        send(vec![w(ctrl, true), w(Modifiers::NONE, false)]);
        assert!(edit.guard_ime_keys(&ctx) && edit.ime_composing);
        assert!(ctx.input(command_press).is_none());
        ctx.input(|i| assert_eq!(i.events, [w(Modifiers::NONE, false)]));

        send(vec![Event::Ime(egui::ImeEvent::Commit("你".into())), w(ctrl, true)]);
        assert!(edit.guard_ime_keys(&ctx) && !edit.ime_composing);
        assert!(ctx.input(command_press).is_none());
        ctx.input(|i| assert_eq!(i.events, [Event::Ime(egui::ImeEvent::Commit("你".into()))]));

        send(vec![w(Modifiers::NONE, true), w(ctrl, true), w(Modifiers::NONE, false)]);
        assert!(!edit.guard_ime_keys(&ctx));
        assert_eq!(ctx.input(command_press).map(|(n, c)| (n, c.action)), Some((1, "CloseTab")));
        ctx.input(|i| assert_eq!(i.events, [
            w(Modifiers::NONE, true), w(Modifiers::COMMAND, true), w(Modifiers::NONE, false),
        ]));
    }
}
