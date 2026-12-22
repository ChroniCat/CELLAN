//! 「查找录入」和「两表核对」共用：选两张表、认表头、配匹配列。

use super::split::{SplitView, column_caption, header_spin};
use crate::i18n::pick;
use crate::ui_kit;
use eframe::egui;
use sheetcore::lookup_fill::{self, MAX_KEYS};
use sheetcore::sheet_split::{self, SplitColumn, SplitLayout};

/// 自动挑选另一张表时最多看这么多张，打开弹窗不随表的数量变慢。
const GUESS_SHEETS: usize = 50;

/// 匹配列下拉框的宽度。一行还要放下“移除”和“再加一列”，英文更长。
const KEY_WIDTH: f32 = 132.0;

/// 一张表的表头和列名，内容没变就不重新识别。
struct Table {
    stamp: (u64, u64, Option<Option<u32>>),
    auto: SplitLayout,
    layout: SplitLayout,
    columns: Vec<SplitColumn>,
}

/// 每张表的 (身份, 内容版本, 样式版本, 隐藏行版本)
pub(super) type SheetStamps = [(u64, u64, u64, u64); 2];

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Refresh {
    Same,
    /// 只是内容或表头变了，保留用户的选择
    Changed,
    /// 换了表，重新给默认值
    Fresh,
}

pub(super) struct SheetPair {
    salt: &'static str,
    pub ids: [u64; 2],
    /// 打开弹窗时的表和活动单元格，用来认出用户指的是哪块数据
    origin: (u64, (u32, u32)),
    tables: [Option<Table>; 2],
    /// 手动指定的表头行；`None` 自动识别，`Some(None)` 没有表头
    pub headers: [Option<Option<u32>>; 2],
    /// 默认选项对应的两张表
    defaults_for: Option<[u64; 2]>,
    /// (第一张表的列, 第二张表的列)
    pub keys: Vec<(u32, u32)>,
}

impl SheetPair {
    /// `first` 是当前表，另一张自动挑选。
    pub(super) fn new(
        salt: &'static str,
        first: u64,
        active: (u32, u32),
        view: &SplitView<'_>,
    ) -> Self {
        Self {
            salt,
            ids: [first, guess_other(first, active, view)],
            origin: (first, active),
            tables: [None, None],
            headers: [None, None],
            defaults_for: None,
            keys: Vec::new(),
        }
    }

    pub(super) fn columns(&self, side: usize) -> &[SplitColumn] {
        self.tables[side].as_ref().map_or(&[], |t| &t.columns)
    }

    /// 两张表都有数据时的位置。
    pub(super) fn layouts(&self) -> Option<[SplitLayout; 2]> {
        let [Some(a), Some(b)] = &self.tables else { return None };
        Some([a.layout, b.layout])
    }

    pub(super) fn is_key(&self, side: usize, col: u32) -> bool {
        self.keys.iter().any(|k| [k.0, k.1][side] == col)
    }

    pub(super) fn has_column(&self, side: usize, col: u32) -> bool {
        self.columns(side).iter().any(|c| c.col == col)
    }

    pub(super) fn stamps(&self, view: &SplitView<'_>) -> Option<SheetStamps> {
        let stamp = |id| {
            view.sheet(id).map(|(_, sh)| {
                (
                    sh.identity,
                    sh.cell_revision(),
                    sh.display_style_revision(),
                    sh.hidden_rows.revision(),
                )
            })
        };
        Some([stamp(self.ids[0])?, stamp(self.ids[1])?])
    }

    /// 重新识别变过的表，并整理匹配列。
    pub(super) fn refresh(&mut self, view: &SplitView<'_>) -> Refresh {
        let mut changed = false;
        for (side, id) in self.ids.into_iter().enumerate() {
            let Some((_, sh)) = view.sheet(id) else {
                changed |= self.tables[side].take().is_some();
                continue;
            };
            let stamp = (sh.identity, sh.cell_revision(), self.headers[side]);
            if self.tables[side].as_ref().is_some_and(|t| t.stamp == stamp) {
                continue;
            }
            let active = if id == self.origin.0 { self.origin.1 } else { (0, 0) };
            let had = self.tables[side].take().is_some();
            self.tables[side] = sheet_split::detect_layout(sh, active).map(|auto| {
                let layout = self.headers[side].map_or(auto, |h| auto.with_header(h));
                let book = view.book;
                let columns = sheet_split::columns(sh, &book.styles, book.date_system, &layout);
                Table { stamp, auto, layout, columns }
            });
            changed |= had || self.tables[side].is_some();
        }
        if !changed {
            return Refresh::Same;
        }
        if self.layouts().is_none() {
            self.defaults_for = None;
            return Refresh::Changed;
        }
        let fresh = self.defaults_for != Some(self.ids);
        self.defaults_for = Some(self.ids);
        if fresh {
            self.keys.clear();
        }
        let mut keys = std::mem::take(&mut self.keys);
        keys.retain(|k| self.has_column(0, k.0) && self.has_column(1, k.1));
        if keys.is_empty() {
            let (own, theirs) = (self.columns(0), self.columns(1));
            let fallback = || {
                let own = own.iter().find(|c| c.col == self.origin.1.1).or(own.first())?;
                Some((own.col, theirs.first()?.col))
            };
            keys.extend(lookup_fill::suggest_key(own, theirs).or_else(fallback));
        }
        self.keys = keys;
        if fresh { Refresh::Fresh } else { Refresh::Changed }
    }

    /// 选表的下拉框，不列出 `except`。换了表返回真。
    pub(super) fn sheet_combo(
        &mut self,
        ui: &mut egui::Ui,
        view: &SplitView<'_>,
        side: usize,
        except: u64,
    ) -> bool {
        let id = self.ids[side];
        let current =
            if id == except { "" } else { view.sheet(id).map_or("", |(_, s)| s.name.as_str()) };
        let mut picked = None;
        let _ = ui_kit::combo_box_custom(ui, (self.salt, "sheet", side), current, 250.0, |ui, close| {
            for s in view.book.sheets.iter().filter(|s| !s.hidden && s.identity != except) {
                if ui_kit::combo_option_row(ui, &s.name, s.identity == id, 238.0).clicked() {
                    picked = Some(s.identity);
                    *close = true;
                }
            }
        });
        let Some(new) = picked.filter(|&new| new != id) else { return false };
        self.headers[side] = None;
        if new == self.ids[1 - side] {
            // 选到了另一边正用着的表，两边对调。
            self.ids[1 - side] = id;
            self.headers.swap(0, 1);
        }
        self.ids[side] = new;
        true
    }

    pub(super) fn header_row(&mut self, ui: &mut egui::Ui, side: usize) {
        let Some(table) = &self.tables[side] else { return };
        ui.label(
            egui::RichText::new(pick("表头行", "Header row"))
                .color(crate::theme::palette().text_weak),
        );
        ui.push_id((self.salt, "header", side), |ui| {
            header_spin(ui, &table.layout, &table.auto, &mut self.headers[side]);
        });
    }

    pub(super) fn key_rows(&mut self, ui: &mut egui::Ui, hint: &str) {
        let mut remove = None;
        let count = self.keys.len();
        for i in 0..count {
            let label = if i == 0 { pick("匹配列", "Match") } else { pick("并且", "And") };
            ui_kit::field(ui, label, |ui| {
                let (own, theirs) = self.keys[i];
                if let Some(c) = column_combo(ui, (self.salt, "own", i), self.columns(0), own, KEY_WIDTH) {
                    self.keys[i].0 = c;
                }
                ui.label("=");
                if let Some(c) =
                    column_combo(ui, (self.salt, "theirs", i), self.columns(1), theirs, KEY_WIDTH)
                {
                    self.keys[i].1 = c;
                }
                if count > 1 && ui_kit::small_action(ui, pick("移除", "Remove")).clicked() {
                    remove = Some(i);
                }
                if i + 1 == count
                    && count < MAX_KEYS
                    && let Some(next) = self.spare_key()
                    && ui_kit::small_action(ui, pick("+ 再加一列", "+ Add Column"))
                        .on_hover_text(hint)
                        .clicked()
                {
                    self.keys.push(next);
                }
            });
        }
        if let Some(i) = remove {
            self.keys.remove(i);
        }
    }

    /// 还没用来匹配的一对列，优先同名。
    fn spare_key(&self) -> Option<(u32, u32)> {
        let free = |side: usize| self.columns(side).iter().filter(move |c| !self.is_key(side, c.col));
        free(0)
            .find_map(|t| {
                let s = lookup_fill::same_title(self.columns(1), &t.title)?;
                (!self.is_key(1, s)).then_some((t.col, s))
            })
            .or_else(|| Some((free(0).next()?.col, free(1).next()?.col)))
    }
}

pub(super) fn column_combo(
    ui: &mut egui::Ui,
    salt: impl std::hash::Hash,
    columns: &[SplitColumn],
    current: u32,
    width: f32,
) -> Option<u32> {
    let text = columns.iter().find(|c| c.col == current).map(column_caption).unwrap_or_default();
    let mut picked = None;
    let _ = ui_kit::combo_box_custom(ui, salt, &text, width, |ui, close| {
        for c in columns {
            if ui_kit::combo_option_row(ui, &column_caption(c), c.col == current, width - 12.0)
                .clicked()
            {
                picked = Some(c.col);
                *close = true;
            }
        }
    });
    picked
}

/// 默认的另一张表：第一张和当前表有同名列的表，编号列优先；都没有就取第一张其他表。
fn guess_other(first: u64, active: (u32, u32), view: &SplitView<'_>) -> u64 {
    let book = view.book;
    let columns = |sh, active| {
        sheet_split::detect_layout(sh, active)
            .map(|l| sheet_split::columns(sh, &book.styles, book.date_system, &l))
            .unwrap_or_default()
    };
    let own = view.sheet(first).map(|(_, sh)| columns(sh, active)).unwrap_or_default();
    let others = || book.sheets.iter().filter(|s| !s.hidden && s.identity != first);
    others()
        .take(GUESS_SHEETS)
        .find(|sh| lookup_fill::suggest_key(&own, &columns(sh, (0, 0))).is_some())
        .or_else(|| others().next())
        .map_or(first, |s| s.identity)
}

/// 「甲、乙 等」
pub(super) fn listed(samples: &[String], count: usize) -> String {
    let more = if count > samples.len() { pick(" 等", ", …") } else { "" };
    format!("{}{more}", samples.join(pick("、", ", ")))
}
