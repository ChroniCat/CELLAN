//! 最近文件菜单按完整路径绑定。只使用行缓存，选中命令后才由宿主访问系统服务。
use std::path::{Path, PathBuf};

use eframe::egui::{self, Id, Key, Modifiers, Pos2, Rect, Sense, Vec2};

use super::{HomePageAction, HomeRecentEntry, Icon, paint_fitted_label, pick, theme, ui_kit};
use crate::recent::ShellAction;

#[derive(Clone, Default)]
pub(super) struct RecentMenu {
    pub(super) path: PathBuf,
    pos: Pos2,
    focus: Option<usize>,
    last_pass: u64,
}

fn menu_id() -> Id {
    Id::new("home_recent_menu")
}

impl RecentMenu {
    pub(super) fn take(ctx: &egui::Context) -> Option<Self> {
        // 离开主页或切到模板库后不要恢复过期菜单。
        let pass = ctx.cumulative_pass_nr();
        ctx.data_mut(|d| d.remove_temp::<Self>(menu_id()))
            .filter(|m| m.last_pass + 1 == pass)
    }

    pub(super) fn new(ctx: &egui::Context, path: &Path, row: Rect, keyboard: bool) -> Self {
        ui_kit::close_text_edit_context_menu(ctx);
        ui_kit::clear_popup_dismiss_pass(ctx, menu_id().with("dismiss"));
        let anchor = row.left_center() + Vec2::new(54.0, 0.0);
        Self {
            path: path.to_owned(),
            pos: if keyboard {
                anchor
            } else {
                ctx.pointer_interact_pos().unwrap_or(anchor)
            },
            focus: keyboard.then_some(0),
            last_pass: ctx.cumulative_pass_nr(),
        }
    }

    pub(super) fn show(
        mut self,
        ui: &mut egui::Ui,
        entry: &HomeRecentEntry,
        allow_prune: bool,
    ) -> Option<HomePageAction> {
        use Command::*;
        let pin_label = if entry.pinned {
            pick("取消固定", "Unpin")
        } else {
            pick("固定到顶部", "Pin to top")
        };
        let mut items = vec![
            (Open, Icon::Open, pick("打开", "Open")),
            (Rename, Icon::NameTag, pick("重命名", "Rename")),
            (
                Reveal,
                Icon::FolderPlus,
                pick("打开文件位置", "Open file location"),
            ),
            (
                Backups,
                Icon::Revision,
                pick("查找此文件的备份", "Find backups"),
            ),
            (Properties, Icon::About, pick("文件属性", "File properties")),
            (CopyFile, Icon::Copy, pick("复制文件", "Copy file")),
            (
                CopyPath,
                Icon::DocLink,
                pick("复制文件路径", "Copy file path"),
            ),
            (
                CopyFolder,
                Icon::Link,
                pick("复制文件夹路径", "Copy folder path"),
            ),
            (CopyName, Icon::Sheet, pick("复制文件名", "Copy file name")),
            (
                CopyStem,
                Icon::NameTag,
                pick("复制文件名（不含扩展名）", "Copy name without extension"),
            ),
            (Pin, Icon::Pin, pin_label),
            (
                Relink,
                Icon::Find,
                pick("重新定位文件…", "Locate moved file…"),
            ),
            (
                Remove,
                Icon::Close,
                pick("从最近列表移除", "Remove from recent"),
            ),
            (
                Prune,
                Icon::Eraser,
                pick("清理失效记录", "Clean missing entries"),
            ),
        ];
        if !allow_prune {
            items.pop();
        }
        if crate::my_templates::store::is_xls(&entry.path) {
            items.insert(2, (Convert, Icon::Sheet, pick("转换为 XLSX", "Convert to XLSX")));
        }
        let ctx = ui.ctx();
        let pass = ctx.cumulative_pass_nr();
        let opening = self.last_pass == pass;
        let id = menu_id();
        let screen = ctx.screen_rect().shrink(5.0);
        let width = if crate::i18n::is_en() {
            242.0_f32
        } else {
            218.0_f32
        };
        let height =
            14.0 + 42.0 + items.len() as f32 * 27.0 + if allow_prune { 21.0 } else { 14.0 };
        let size = Vec2::new(width, height).min(screen.size());
        let pos = self.pos.min(screen.max - size).max(screen.min);
        let mut chosen = None;
        let navigate = ctx.input_mut(|i| {
            let n = items.len();
            self.focus = if i.consume_key(Modifiers::NONE, Key::ArrowDown)
                || i.consume_key(Modifiers::NONE, Key::Tab)
            {
                Some(self.focus.map_or(0, |k| (k + 1) % n))
            } else if i.consume_key(Modifiers::NONE, Key::ArrowUp)
                || i.consume_key(Modifiers::SHIFT, Key::Tab)
            {
                Some(self.focus.map_or(n - 1, |k| (k + n - 1) % n))
            } else if i.consume_key(Modifiers::NONE, Key::Home) {
                Some(0)
            } else if i.consume_key(Modifiers::NONE, Key::End) {
                Some(n - 1)
            } else {
                return opening;
            };
            true
        });
        if let Some(index) = self.focus
            && ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::Enter)
                    || i.consume_key(Modifiers::NONE, Key::Space)
            })
        {
            chosen = items.get(index).map(|item| item.0);
        }
        // 弹层外单击只收起菜单，不将一次按下透传给下方的打开或移除按钮。
        ui.interact(ui.clip_rect(), id.with("backdrop"), Sense::click());
        let area = egui::Area::new(id)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .default_size(size)
            .movable(false)
            .show(ctx, |ui| {
                ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                    ui.set_width((size.x - 14.0).max(1.0));
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui_kit::style_list_scrollbar(ui);
                    let mut scroll = egui::ScrollArea::vertical()
                        .max_height((size.y - 14.0).max(1.0))
                        .auto_shrink([false, true]);
                    if opening {
                        scroll = scroll.vertical_scroll_offset(0.0);
                    }
                    scroll.show(ui, |ui| {
                        header(ui, entry);
                        for (index, &(cmd, icon, label)) in items.iter().enumerate() {
                            if matches!(cmd, CopyFile | Pin | Prune) {
                                separator(ui);
                            }
                            let r = ui_kit::popup_icon_item(ui, icon, label, true);
                            if navigate && self.focus == Some(index) {
                                r.request_focus();
                                r.scroll_to_me(None);
                            }
                            if r.clicked() {
                                chosen = Some(cmd);
                            }
                            if let Some(hint) = cmd.hint() {
                                r.on_hover_text(hint);
                            }
                        }
                    });
                });
            });
        let escape = ctx.input(|i| i.key_pressed(Key::Escape));
        if chosen.is_some()
            || ui_kit::should_dismiss_popup(ctx, id.with("dismiss"), &[area.response.rect])
        {
            let row_id = Id::new(("home_row", &self.path));
            if (escape || chosen.is_some())
                && ctx.viewport(|v| v.this_pass.widgets.get(row_id).is_some())
            {
                ctx.memory_mut(|m| m.request_focus(row_id));
            }
            ctx.request_repaint();
            return chosen.map(|cmd| cmd.action(self.path));
        }
        self.last_pass = pass;
        ctx.data_mut(|d| d.insert_temp(id, self));
        None
    }
}

fn header(ui: &mut egui::Ui, entry: &HomeRecentEntry) {
    let pal = theme::palette();
    let (row, tip) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 35.0), Sense::hover());
    let text = row.shrink2(Vec2::new(10.0, 0.0));
    let (name, dir) = text.split_top_bottom_at_y(text.top() + 18.0);
    paint_fitted_label(
        ui.painter(),
        name,
        &entry.name,
        ui_kit::medium_in(ui.ctx(), 12.0),
        pal.text,
    );
    paint_fitted_label(
        ui.painter(),
        dir,
        &entry.short_dir,
        egui::FontId::proportional(11.0),
        pal.text_weak,
    );
    tip.on_hover_text(entry.path.display().to_string());
    separator(ui);
}

fn separator(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 7.0), Sense::hover());
    ui.painter().hline(
        r.x_range(),
        r.center().y,
        egui::Stroke::new(1.0_f32, theme::palette().card_border),
    );
}

#[derive(Clone, Copy)]
enum Command {
    Open,
    Convert,
    Rename,
    Reveal,
    Backups,
    Properties,
    CopyFile,
    CopyPath,
    CopyFolder,
    CopyName,
    CopyStem,
    Pin,
    Relink,
    Remove,
    Prune,
}

impl Command {
    fn hint(self) -> Option<&'static str> {
        match self {
            Self::Rename => Some(pick(
                "在原文件夹中重命名文件（F2）",
                "Rename this file in place (F2)",
            )),
            Self::CopyFile => Some(pick(
                "可在资源管理器中粘贴磁盘上的文件",
                "Paste the saved file in Explorer",
            )),
            Self::Relink => Some(pick(
                "文件移动或改名后，选择新位置。仅更新此条记录",
                "Update just this entry after moving or renaming a file",
            )),
            Self::Remove => Some(pick(
                "仅移除记录，保留磁盘上的文件",
                "Keep the file on disk",
            )),
            Self::Convert => Some(pick(
                "在原文件夹中生成已保存版本的 XLSX 副本，保留原件",
                "Create an XLSX copy of the saved file in the same folder. The original stays unchanged.",
            )),
            Self::Prune => Some(pick(
                "清理整个列表中文件已不存在的记录，保留固定和暂时无法访问的记录",
                "Keep pinned and unreachable entries when cleaning the list",
            )),
            _ => None,
        }
    }

    fn action(self, path: PathBuf) -> HomePageAction {
        use HomePageAction::*;
        match self {
            Self::Open => OpenRecent(path),
            Self::Convert => ConvertXls(path),
            Self::Rename => RenameRecent(path),
            Self::Reveal => RecentShell(path, ShellAction::Reveal),
            Self::Backups => SearchBackups(path),
            Self::Properties => RecentShell(path, ShellAction::Properties),
            Self::CopyFile => CopyRecentFile(path),
            Self::CopyPath => CopyRecentText(crate::recent::display_path(&path)),
            Self::CopyFolder => CopyRecentText(
                path.parent()
                    .map(crate::recent::display_path)
                    .unwrap_or_default(),
            ),
            Self::CopyName => CopyRecentText(
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            ),
            Self::CopyStem => CopyRecentText(
                path.file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            ),
            Self::Pin => TogglePin(path),
            Self::Relink => RelinkRecent(path),
            Self::Remove => RemoveRecent(path),
            Self::Prune => PruneMissingRecent,
        }
    }
}
