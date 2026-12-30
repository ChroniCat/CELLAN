use super::*;

const SHOW_ALL_COMMENTS_CAP: usize = 64;
const SHOW_ALL_COMMENTS_CACHE_ID: &str = "grid_show_all_comment_keys_cache";
const COMMENT_LAYOUT_CACHE_ID: &str = "grid_comment_callout_layout_cache";
const COMMENT_LAYOUT_CACHE_CAP: usize = 96;
const COMMENT_FOOTER_BTN_CACHE_CAP: usize = 16;

#[derive(Clone, PartialEq)]
struct CommentLayoutEpoch {
    ppp_bits: u32,
    fonts_gen: u64,
    font_atlas: grid_render_cache::FontAtlasId,
    is_en: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CommentCardLayoutKey {
    doc_uid: u64,
    sheet_identity: u64,
    row: u32,
    col: u32,
    content_fp: u64,
    zoom_bits: u32,
    max_card_w_bits: u32,
    max_body_h_bits: u32,
    edit_blocked: bool,
    body_color: [u8; 4],
    hdr_color: [u8; 4],
}

#[derive(Clone)]
struct CachedCommentCardLayout {
    last_used_gen: u64,
    avatar_author: std::sync::Arc<str>,
    text: std::sync::Arc<str>,
    hdr_galley: std::sync::Arc<egui::Galley>,
    body_galley: std::sync::Arc<egui::Galley>,
    footer_label_galley: Option<std::sync::Arc<egui::Galley>>,
    box_w: f32,
    est_box_h: f32,
    footer_h: f32,
    needs_scroll: bool,
}

#[derive(Default)]
struct CommentCalloutLayoutCache {
    epoch: Option<CommentLayoutEpoch>,
    frame_gen: u64,
    entries: std::collections::HashMap<CommentCardLayoutKey, CachedCommentCardLayout>,
    footer_btns: std::collections::HashMap<(&'static str, [u8; 4]), std::sync::Arc<egui::Galley>>,
    resolves: u64,
    layouts: u64,
}

impl CommentCalloutLayoutCache {
    fn sync_epoch(&mut self, epoch: CommentLayoutEpoch) {
        if self.epoch.as_ref() != Some(&epoch) {
            self.entries.clear();
            self.footer_btns.clear();
            self.epoch = Some(epoch);
        }
        self.frame_gen = self.frame_gen.wrapping_add(1);
    }

    fn get_card(&mut self, key: &CommentCardLayoutKey) -> Option<CachedCommentCardLayout> {
        let cur_gen = self.frame_gen;
        let entry = self.entries.get_mut(key)?;
        entry.last_used_gen = cur_gen;
        Some(entry.clone())
    }

    fn insert_card(&mut self, key: CommentCardLayoutKey, mut entry: CachedCommentCardLayout, layout_calls: u64) {
        entry.last_used_gen = self.frame_gen;
        self.entries.insert(key, entry);
        self.resolves = self.resolves.saturating_add(1);
        self.layouts = self.layouts.saturating_add(layout_calls);
        while self.entries.len() > COMMENT_LAYOUT_CACHE_CAP {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used_gen)
                .map(|(k, _)| *k)
            {
                self.entries.remove(&oldest_key);
            } else {
                break;
            }
        }
    }

    fn get_footer_btn(
        &self,
        tag: &'static str,
        hdr_color: [u8; 4],
    ) -> Option<std::sync::Arc<egui::Galley>> {
        self.footer_btns.get(&(tag, hdr_color)).cloned()
    }

    fn insert_footer_btn(
        &mut self,
        tag: &'static str,
        hdr_color: [u8; 4],
        galley: std::sync::Arc<egui::Galley>,
    ) {
        if self.footer_btns.len() >= COMMENT_FOOTER_BTN_CACHE_CAP {
            self.footer_btns.clear();
        }
        self.footer_btns.insert((tag, hdr_color), galley);
        self.layouts = self.layouts.saturating_add(1);
    }
}

fn comment_layout_cache(
    ctx: &egui::Context,
) -> std::sync::Arc<std::sync::Mutex<CommentCalloutLayoutCache>> {
    let id = egui::Id::new(COMMENT_LAYOUT_CACHE_ID);
    if let Some(arc) = ctx.data(|d| {
        d.get_temp::<std::sync::Arc<std::sync::Mutex<CommentCalloutLayoutCache>>>(id)
    }) {
        return arc;
    }
    let arc = std::sync::Arc::new(std::sync::Mutex::new(CommentCalloutLayoutCache::default()));
    ctx.data_mut(|d| {
        d.insert_temp(id, std::sync::Arc::clone(&arc));
    });
    arc
}

/// 零堆分配计算单元格批注/线程内容指纹、卡片类型与是否为长卡片，用于在缓存命中时跳过所有字符串克隆。
fn comment_fingerprint_and_kind(
    sh: &sheetcore::model::Sheet,
    key: sheetcore::model::CellRef,
) -> Option<(u64, crate::comments_panel::CommentCardKind, bool)> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Some(tc) = sh.threads.get(&key) {
        1u8.hash(&mut h);
        tc.resolved.hash(&mut h);
        tc.entries.len().hash(&mut h);
        let mut lines = usize::from(tc.resolved);
        let mut chars = if tc.resolved { 5 } else { 0 };
        for (i, e) in tc.entries.iter().enumerate() {
            e.author.hash(&mut h);
            e.text.hash(&mut h);
            lines += e.text.bytes().filter(|&b| b == b'\n').count() + 1;
            chars += e.text.chars().count();
            if i > 0 && !e.author.is_empty() {
                chars += e.author.chars().count() + 1;
            }
        }
        let is_long = lines.max(1) > 10 || chars > 260;
        let kind = if tc.resolved {
            crate::comments_panel::CommentCardKind::ThreadedResolved
        } else {
            crate::comments_panel::CommentCardKind::ThreadedOpen
        };
        return Some((h.finish(), kind, is_long));
    }
    let n = sh.notes.get(&key)?;
    0u8.hash(&mut h);
    n.author.hash(&mut h);
    n.text.hash(&mut h);
    let lines = n.text.bytes().filter(|&b| b == b'\n').count() + 1;
    let is_long = lines > 10 || n.text.chars().count() > 260;
    Some((h.finish(), crate::comments_panel::CommentCardKind::LegacyNote, is_long))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ShowAllCommentKeysKey {
    doc_uid: u64,
    sheet_identity: u64,
    doc_gen: u64,
    wb_epoch: u64,
    notes_len: usize,
    threads_len: usize,
}

#[derive(Clone)]
struct ShowAllCommentKeysCache {
    key: ShowAllCommentKeysKey,
    keys: std::sync::Arc<[(u32, u32)]>,
    all: std::sync::Arc<[(u32, u32)]>,
    builds: u64,
}

impl SheetApp {
    /// 缓存当前表排序去重后的批注索引，保留前 64 项用于小表和已有调用。
    /// 大表绘制要按可见区域查找，不能在视口裁剪前截断。
    pub(crate) fn cached_show_all_comment_keys(
        &self,
        ctx: &egui::Context,
    ) -> std::sync::Arc<[(u32, u32)]> {
        let Some(sh) = self.wb.sheets.get(self.sheet_idx) else {
            return std::sync::Arc::from(Vec::new());
        };
        let cache_key = ShowAllCommentKeysKey {
            doc_uid: self.doc_uid,
            sheet_identity: sh.identity,
            doc_gen: self.doc_gen,
            wb_epoch: self.workspace.wb_epoch,
            notes_len: sh.notes.len(),
            threads_len: sh.threads.len(),
        };
        let id = egui::Id::new(SHOW_ALL_COMMENTS_CACHE_ID);
        let hit: Option<std::sync::Arc<[(u32, u32)]>> = ctx.data(|d| {
            d.get_temp::<ShowAllCommentKeysCache>(id)
                .filter(|e| e.key == cache_key)
                .map(|e| std::sync::Arc::clone(&e.keys))
        });
        if let Some(keys) = hit {
            return keys;
        }
        let all: std::sync::Arc<[(u32, u32)]> = self.sheet_comment_keys(self.sheet_idx).into();
        let arc = if all.len() <= SHOW_ALL_COMMENTS_CAP {
            all.clone()
        } else {
            std::sync::Arc::from(&all[..SHOW_ALL_COMMENTS_CAP])
        };
        ctx.data_mut(|d| {
            let prev_builds = d
                .get_temp::<ShowAllCommentKeysCache>(id)
                .map_or(0, |e| e.builds);
            d.insert_temp(
                id,
                ShowAllCommentKeysCache {
                    key: cache_key,
                    all,
                    keys: std::sync::Arc::clone(&arc),
                    builds: prev_builds.saturating_add(1),
                },
            );
        });
        arc
    }

    fn all_comment_anchors(&self, ctx: &egui::Context) -> std::sync::Arc<[(u32, u32)]> {
        let head = self.cached_show_all_comment_keys(ctx);
        if head.len() < SHOW_ALL_COMMENTS_CAP {
            return head;
        }
        ctx.data(|d| {
            d.get_temp::<ShowAllCommentKeysCache>(egui::Id::new(SHOW_ALL_COMMENTS_CACHE_ID))
                .map(|cache| cache.all).unwrap_or(head)
        })
    }

    /// 显式重新显示批注浮签（取消同格的关闭抑制与「显示全部」隐藏状态）。
    pub(crate) fn reveal_comment_display(
        &mut self,
        sheet_id: u64,
        key: sheetcore::model::CellRef,
    ) {
        self.doc.comments.hidden_in_show_all.remove(&(sheet_id, key));
        if self.interaction.dismissed_selected_comment == Some((sheet_id, key)) {
            self.interaction.dismissed_selected_comment = None;
        }
        if self.interaction.dismissed_hover_comment == Some((sheet_id, key)) {
            self.interaction.dismissed_hover_comment = None;
        }
    }

    /// 批注浮签右上角 `×`：仅关闭该批注浮签的显示，不删除批注内容，也不改动当前选区与撤销历史。
    pub(crate) fn close_comment_callout(
        &mut self,
        ctx: &egui::Context,
        sid: u64,
        key: sheetcore::model::CellRef,
        readonly: bool,
    ) {
        if !readonly {
            self.doc.comments.pinned_comments.remove(&(sid, key));
            let active_sheet_id = self.wb.sheet(self.sheet_idx).identity;
            let (sr1, sc1, _, _) = self
                .wb
                .sheet(self.sheet_idx)
                .merge_at(self.sel.0, self.sel.1)
                .unwrap_or((self.sel.0, self.sel.1, self.sel.0, self.sel.1));
            let sel_anchor = sheetcore::model::CellRef::new(sr1, sc1);
            if sid == active_sheet_id && key == sel_anchor {
                self.interaction.dismissed_selected_comment = Some((sid, key));
            }
            if self.app.show_all_comments {
                self.doc.comments.hidden_in_show_all.insert((sid, key));
                let keys = self.all_comment_anchors(ctx);
                let sh = self.wb.sheet(self.sheet_idx);
                let any_remaining = keys.iter().any(|&(kr, kc)| {
                    let (mr1, mc1, _, _) = sh.merge_at(kr, kc).unwrap_or((kr, kc, kr, kc));
                    !self
                        .doc
                        .comments
                        .hidden_in_show_all
                        .contains(&(active_sheet_id, sheetcore::model::CellRef::new(mr1, mc1)))
                });
                if !any_remaining {
                    if self
                        .doc
                        .comments
                        .hidden_in_show_all
                        .contains(&(active_sheet_id, sel_anchor))
                    {
                        self.interaction.dismissed_selected_comment =
                            Some((active_sheet_id, sel_anchor));
                    }
                    self.app.show_all_comments = false;
                    self.doc.comments.hidden_in_show_all.clear();
                }
            }
        }
        if self
            .interaction
            .note_hover_hold
            .is_some_and(|(hsid, hkey, _)| hsid == sid && hkey == key)
        {
            self.interaction.note_hover_hold = None;
        }
        if readonly || !self.app.show_all_comments {
            self.interaction.dismissed_hover_comment = Some((sid, key));
        }
        self.status = format!("已关闭 {} 的批注显示", cell_name(key.row, key.col));
        ctx.request_repaint();
    }

    pub(super) fn draw_grid_comments(&mut self, ctx: &egui::Context, surface: &GridSurface, has_notes: bool) {
        let view = surface.view;
        let pg = surface.view.page;
        let origin = surface.view.rect.min;
        let head_w = surface.view.header.x;
        let hh = surface.view.header.y;
        let resp = surface.response;
        let is_split = surface.view.split;
        let fx = surface.view.x.frozen_index;
        let fy = surface.view.y.frozen_index;
        let cols = surface.view.x.axis;
        let rows = surface.view.y.axis;
        let body_x = surface.view.x.body_start;
        let body_y = surface.view.y.body_start;
        let readonly = surface.readonly;
        if self.doc.view.split_panes.is_some() && readonly {
            return;
        }
        if !readonly {
            self.interaction.last_comment_callout_rects.clear();
        }
        // 计算任意（可能合并的）单元格在当前窗格中的精确屏幕矩形与所属窗格裁剪边界：
        // 彻底修复冻结首行/首列末尾格调用 view.x.position(mc2+1)/view.y.position(mr2+1) 跌入滚动区导致浮签漂移或穿模的问题。
        let cell_screen_bounds = |mr1: u32, mc1: u32, mr2: u32, mc2: u32| -> Option<(Rect, Rect)> {
            let (left, right, clip_l, clip_r) = if pg.is_some() {
                (view.x.position(mc1), view.x.position(mc2 + 1), origin.x + head_w, resp.rect.right())
            } else if !is_split {
                if mc2 < fx {
                    (
                        view.x.frozen(mc1),
                        view.x.frozen(mc2) + cols.size(mc2),
                        origin.x + head_w,
                        body_x.min(resp.rect.right()),
                    )
                } else if mc1 >= fx {
                    (view.x.body(mc1), view.x.body(mc2) + cols.size(mc2), body_x, resp.rect.right())
                } else {
                    (
                        view.x.frozen(mc1),
                        (view.x.body(mc2) + cols.size(mc2)).max(body_x),
                        origin.x + head_w,
                        resp.rect.right(),
                    )
                }
            } else {
                (
                    view.x.position(mc1),
                    view.x.position(mc2) + cols.size(mc2),
                    origin.x + head_w,
                    resp.rect.right(),
                )
            };
            let (top, bottom, clip_t, clip_b) = if pg.is_some() {
                (view.y.position(mr1), view.y.position(mr2 + 1), origin.y + hh, resp.rect.bottom())
            } else if !is_split {
                if mr2 < fy {
                    (
                        view.y.frozen(mr1),
                        view.y.frozen(mr2) + rows.size(mr2),
                        origin.y + hh,
                        body_y.min(resp.rect.bottom()),
                    )
                } else if mr1 >= fy {
                    (view.y.body(mr1), view.y.body(mr2) + rows.size(mr2), body_y, resp.rect.bottom())
                } else {
                    (
                        view.y.frozen(mr1),
                        (view.y.body(mr2) + rows.size(mr2)).max(body_y),
                        origin.y + hh,
                        resp.rect.bottom(),
                    )
                }
            } else {
                (
                    view.y.position(mr1),
                    view.y.position(mr2) + rows.size(mr2),
                    origin.y + hh,
                    resp.rect.bottom(),
                )
            };
            if right > left && bottom > top
                && right > clip_l && left < clip_r && bottom > clip_t && top < clip_b
            {
                Some((
                    Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom)),
                    Rect::from_min_max(egui::pos2(clip_l, clip_t), egui::pos2(clip_r, clip_b)),
                ))
            } else {
                None
            }
        };

        // 记录当前活动格（归一化合并锚点）的屏幕矩形，供就地便签式批注编辑器贴近单元格弹出
        let sel_anchor = if !readonly {
            let active_sheet_id = self.wb.sheet(self.sheet_idx).identity;
            let (sr1, sc1, sr2, sc2) = self
                .wb
                .sheet(self.sheet_idx)
                .merge_at(self.sel.0, self.sel.1)
                .unwrap_or((self.sel.0, self.sel.1, self.sel.0, self.sel.1));
            let anchor = sheetcore::model::CellRef::new(sr1, sc1);
            self.interaction.last_sel_cell_rect = cell_screen_bounds(sr1, sc1, sr2, sc2).map(|(r, _)| r);
            if self.interaction.dismissed_selected_comment != Some((active_sheet_id, anchor)) {
                self.interaction.dismissed_selected_comment = None;
            }
            if !self.app.show_all_comments && !self.doc.comments.hidden_in_show_all.is_empty() {
                self.doc.comments.hidden_in_show_all.clear();
            }
            Some(anchor)
        } else {
            None
        };

        // 交互式批注浮签展示（支持：冻结窗格精准定位、单格固定常显、全部显示自动防重叠、
        // 悬停 180ms 离开宽限、文本可选中/一键复制、点击直编、拖拽调位、长批注内部滚动条）
        // Compare rendering already swapped in the painted workbook.
        let has_any_comments = has_notes || !self.wb.sheet(self.sheet_idx).threads.is_empty();
        if has_any_comments && !self.chrome.dialog_modal && self.interaction.ctx_menu.is_none() && self.dialogs.note.note_edit.is_none() {
            struct VisibleCommentSlot {
                mr1: u32,
                mc1: u32,
                cell_rect: Rect,
                clip_rect: Rect,
                pinned: bool,
                ephemeral: bool,
            }
            enum CalloutAction {
                Copy(u32, u32, String),
                Edit(u32, u32, egui::Pos2),
                TogglePin(u32, u32),
                Close(u64, sheetcore::model::CellRef),
                DragOffset(u64, sheetcore::model::CellRef, egui::Vec2),
                ResetOffset(u64, sheetcore::model::CellRef),
                ScrollJump(u64, sheetcore::model::CellRef, bool),
            }

            let cur_sheet_id = self.wb.sheet(self.sheet_idx).identity;

            // 仅查存在性与合并锚点，零字符串克隆；先做视口可见裁剪，离屏批注完全不触发 resolve 与排版。
            let find_comment_anchor = |hr: u32, hc: u32| -> Option<(u32, u32, u32, u32)> {
                let sh_ref = self.wb.sheet(self.sheet_idx);
                let (mr1, mc1, mr2, mc2) = sh_ref.merge_at(hr, hc).unwrap_or((hr, hc, hr, hc));
                let key = sheetcore::model::CellRef::new(mr1, mc1);
                if sh_ref.threads.contains_key(&key) || sh_ref.notes.contains_key(&key) {
                    Some((mr1, mc1, mr2, mc2))
                } else {
                    None
                }
            };

            let mut slots: Vec<VisibleCommentSlot> = Vec::new();
            let mut seen_keys = std::collections::HashSet::new();
            if self.app.show_all_comments && !readonly {
                let keys = self.all_comment_anchors(ctx);
                let sheet = self.wb.sheet(self.sheet_idx);
                // Skip rows above the body while preserving frozen rows and merged
                // anchors that extend into the viewport. Split panes have independent scrolls.
                let mut first = view.y.index_at(body_y);
                let last = view.y.index_at(resp.rect.bottom()).max(fy);
                if !is_split && first > 0 && !sheet.merges.is_empty() {
                    for (top, _, _, _) in sheet.merges.overlapping_rect(first, 0, first, sheetcore::sync::MAX_COLS - 1) {
                        first = first.min(top);
                    }
                }
                let start = if is_split { 0 } else { keys.partition_point(|&(r, _)| r < first) };
                let frozen = keys[..start].partition_point(|&(r, _)| r < fy);
                for &(kr, kc) in keys[..frozen].iter().chain(&keys[start..]) {
                    if slots.len() >= SHOW_ALL_COMMENTS_CAP || (kr > last && !is_split) {
                        break;
                    }
                    let Some((mr1, mc1, mr2, mc2)) = find_comment_anchor(kr, kc) else {
                        continue;
                    };
                    let card_key = sheetcore::model::CellRef::new(mr1, mc1);
                    if self
                        .doc
                        .comments
                        .hidden_in_show_all
                        .contains(&(cur_sheet_id, card_key))
                    {
                        continue;
                    }
                    let Some((cell_rect, clip_rect)) = cell_screen_bounds(mr1, mc1, mr2, mc2) else {
                        continue;
                    };
                    if !seen_keys.insert((mr1, mc1)) {
                        continue;
                    }
                    let pinned = self
                        .doc
                        .comments
                        .pinned_comments
                        .contains(&(cur_sheet_id, card_key));
                    slots.push(VisibleCommentSlot {
                        mr1,
                        mc1,
                        cell_rect,
                        clip_rect,
                        pinned,
                        ephemeral: false,
                    });
                }
            } else {
                // 1) 单格固定常显批注（先裁剪可见性，再入槽）
                if !readonly && !self.doc.comments.pinned_comments.is_empty() {
                    let mut pin_keys: Vec<(u32, u32)> = self
                        .doc.comments.pinned_comments
                        .iter()
                        .filter(|&&(sid, _)| sid == cur_sheet_id)
                        .map(|&(_, k)| (k.row, k.col))
                        .collect();
                    pin_keys.sort_unstable();
                    for (kr, kc) in pin_keys {
                        if slots.len() >= 32 {
                            break;
                        }
                        let Some((mr1, mc1, mr2, mc2)) = find_comment_anchor(kr, kc) else {
                            continue;
                        };
                        let Some((cell_rect, clip_rect)) = cell_screen_bounds(mr1, mc1, mr2, mc2)
                        else {
                            continue;
                        };
                        if !seen_keys.insert((mr1, mc1)) {
                            continue;
                        }
                        slots.push(VisibleCommentSlot {
                            mr1,
                            mc1,
                            cell_rect,
                            clip_rect,
                            pinned: true,
                            ephemeral: false,
                        });
                    }
                }
                // 2) 动态悬停（含 360ms 移出宽限，便于鼠标跨缝滑入卡片滚轮翻阅/复制/点击编辑）
                let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
                let raw_hovered_anchor = resp
                    .hover_pos()
                    .filter(|pos| pos.x > origin.x + head_w && pos.y > origin.y + hh)
                    .and_then(|pos| {
                        find_comment_anchor(view.y.index_at(pos.y), view.x.index_at(pos.x))
                    });
                let hovered_anchor = match raw_hovered_anchor {
                    Some((mr1, mc1, _, _))
                        if self.interaction.dismissed_hover_comment
                            == Some((cur_sheet_id, sheetcore::model::CellRef::new(mr1, mc1))) =>
                    {
                        None
                    }
                    other => {
                        if let Some((dsid, _)) = self.interaction.dismissed_hover_comment {
                            if dsid == cur_sheet_id || other.is_some() {
                                self.interaction.dismissed_hover_comment = None;
                            }
                        }
                        other
                    }
                };
                let now = std::time::Instant::now();
                let mut dynamic_anchor: Option<(u32, u32, u32, u32)> = None;
                if let Some(ha) = hovered_anchor {
                    self.interaction.note_hover_hold = Some((
                        cur_sheet_id,
                        sheetcore::model::CellRef::new(ha.0, ha.1),
                        now,
                    ));
                    dynamic_anchor = Some(ha);
                } else if let Some((hold_sid, hold_key, last_at)) = self.interaction.note_hover_hold {
                    if hold_sid == cur_sheet_id
                        && pointer_pos.is_some()
                        && now.saturating_duration_since(last_at)
                            <= std::time::Duration::from_millis(360)
                    {
                        if let Some(ha) = find_comment_anchor(hold_key.row, hold_key.col) {
                            dynamic_anchor = Some(ha);
                            ctx.request_repaint_after(std::time::Duration::from_millis(45));
                        } else {
                            self.interaction.note_hover_hold = None;
                        }
                    } else {
                        self.interaction.note_hover_hold = None;
                    }
                }
                // 3) 若无悬停批注，按偏好自动展开当前选中格批注
                if dynamic_anchor.is_none()
                    && !readonly
                    && self.editing.is_none()
                    && self.app.auto_show_selected_comment
                    && sel_anchor.map_or(true, |a| {
                        self.interaction.dismissed_selected_comment != Some((cur_sheet_id, a))
                    })
                {
                    dynamic_anchor = find_comment_anchor(self.sel.0, self.sel.1);
                }
                if let Some((mr1, mc1, mr2, mc2)) = dynamic_anchor {
                    if seen_keys.insert((mr1, mc1)) {
                        if let Some((cell_rect, clip_rect)) = cell_screen_bounds(mr1, mc1, mr2, mc2)
                        {
                            let key = sheetcore::model::CellRef::new(mr1, mc1);
                            let pinned = !readonly
                                && self
                                    .doc
                                    .comments
                                    .pinned_comments
                                    .contains(&(cur_sheet_id, key));
                            slots.push(VisibleCommentSlot {
                                mr1,
                                mc1,
                                cell_rect,
                                clip_rect,
                                pinned,
                                ephemeral: true,
                            });
                        }
                    }
                }
            }

            if slots.is_empty() {
                return;
            }

            let multi_mode = slots.len() > 1;
            let screen = ctx.screen_rect();
            let pal = theme::palette();
            let body_color = pal.text;
            let screen_max_w = (screen.width() - 32.0).max(220.0);
            let screen_body_cap = (screen.height() - 108.0).max(110.0);
            let max_body_h = if multi_mode {
                (screen.height() * 0.30).clamp(150.0, 240.0).min(screen_body_cap)
            } else {
                (screen.height() * 0.48).clamp(200.0, 420.0).min(screen_body_cap)
            };
            let edit_blocked_now = readonly || self.is_edit_blocked();
            let tr = crate::i18n::pick;
            let cache_doc_uid = if readonly { 0 } else { self.doc_uid };
            let zoom_bits = self.doc.view.zoom.to_bits();
            let layout_cache_arc = comment_layout_cache(ctx);
            {
                let epoch = CommentLayoutEpoch {
                    ppp_bits: ctx.pixels_per_point().to_bits(),
                    fonts_gen: system_fonts::generation(),
                    font_atlas: grid_render_cache::FontAtlasId::current(ctx),
                    is_en: crate::i18n::is_en(),
                };
                if let Ok(mut guard) = layout_cache_arc.lock() {
                    guard.sync_epoch(epoch);
                }
            }

            // 引线要低于所有浮签，包括同一帧中相邻单元格的浮签。
            let leader_p = crate::comments_panel::comment_leader_painter(ctx);
            let measure_p = surface.painter;

            let mut occupied: Vec<Rect> = Vec::with_capacity(slots.len());
            let mut actions: Vec<CalloutAction> = Vec::new();
            let mut hovered_card_key: Option<sheetcore::model::CellRef> = None;

            for slot in slots {
                let (cell_rect, clip_rect) = (slot.cell_rect, slot.clip_rect);
                let key = sheetcore::model::CellRef::new(slot.mr1, slot.mc1);
                let (content_fp, card_kind, is_long_card) = {
                    let sh_ref = self.wb.sheet(self.sheet_idx);
                    let Some(res) = comment_fingerprint_and_kind(sh_ref, key) else {
                        continue;
                    };
                    res
                };
                let max_card_w = if multi_mode {
                    320.0f32.min(screen_max_w)
                } else if is_long_card {
                    440.0f32.min(screen_max_w)
                } else {
                    380.0f32.min(screen_max_w)
                };
                let surf = crate::comments_panel::comment_surface_palette(pal, card_kind);
                let (bg_col, hdr_bg, border_col, hdr_color) =
                    (surf.body_bg, surf.header_bg, surf.border, surf.header_fg);
                let layout_key = CommentCardLayoutKey {
                    doc_uid: cache_doc_uid,
                    sheet_identity: cur_sheet_id,
                    row: slot.mr1,
                    col: slot.mc1,
                    content_fp,
                    zoom_bits,
                    max_card_w_bits: max_card_w.to_bits(),
                    max_body_h_bits: max_body_h.to_bits(),
                    edit_blocked: edit_blocked_now,
                    body_color: body_color.to_array(),
                    hdr_color: hdr_color.to_array(),
                };
                let cached = if let Some(hit) = layout_cache_arc
                    .lock()
                    .ok()
                    .and_then(|mut g| g.get_card(&layout_key))
                {
                    hit
                } else {
                    let resolved_content = {
                        let sh_ref = self.wb.sheet(self.sheet_idx);
                        if let Some(tc) = sh_ref.threads.get(&key) {
                            Some((
                                tc.root_author().trim().to_owned(),
                                tc.summary_text(),
                                tc.entries.len(),
                                tc.resolved,
                            ))
                        } else {
                            sh_ref.notes.get(&key).map(|n| {
                                (n.author.trim().to_owned(), n.text.clone(), 0usize, false)
                            })
                        }
                    };
                    let Some((trimmed_author, text_owned, reply_count, resolved)) = resolved_content
                    else {
                        continue;
                    };
                    let avatar_author: std::sync::Arc<str> = if trimmed_author.is_empty() {
                        std::sync::Arc::from("CELLAN")
                    } else {
                        std::sync::Arc::from(trimmed_author.as_str())
                    };
                    let mut hdr = if trimmed_author.is_empty() {
                        cell_name(slot.mr1, slot.mc1)
                    } else {
                        format!("{} · {}", cell_name(slot.mr1, slot.mc1), trimmed_author)
                    };
                    if reply_count > 1 {
                        hdr.push_str(&format!(" ({})", reply_count));
                    }
                    if resolved {
                        hdr.push_str(tr(" [已解决]", " [Resolved]"));
                    }
                    let line_count = text_owned.split('\n').count().max(1);
                    let min_card_w =
                        (if edit_blocked_now { 200.0f32 } else { 236.0f32 }).min(max_card_w);
                    // 预留头像(22px) + 右侧 14px 图标按钮组(编辑态 4×22px，只读态 2×22px)与左右内边距
                    let toolbar_extra = if edit_blocked_now { 88.0 } else { 134.0 };
                    let text_arc: std::sync::Arc<str> = std::sync::Arc::from(text_owned.as_str());
                    let max_body_w = (max_card_w - 20.0).max(100.0).floor();
                    let mut layout_calls = 0u64;

                    // 统一按卡片正文内宽 (max_card_w - 20) 排版一次正文；
                    // 对短卡片 w0 <= box_w - 20 <= max_body_w，无需再做二次 fit 排版。
                    let body_g_initial = measure_p.layout(
                        text_owned,
                        FontId::proportional(12.0),
                        body_color,
                        max_body_w,
                    );
                    layout_calls += 1;

                    let hdr_font = ui_kit::medium_in(ctx, 12.0);
                    let hdr_g_full = measure_p.layout_no_wrap(hdr, hdr_font.clone(), hdr_color);
                    layout_calls += 1;

                    let box_w = (hdr_g_full.size().x + toolbar_extra)
                        .max(body_g_initial.size().x + 26.0)
                        .clamp(min_card_w, max_card_w)
                        .ceil()
                        .min(max_card_w);

                    let hdr_max_w = (box_w - toolbar_extra).max(24.0).floor();
                    let hdr_galley = if hdr_g_full.size().x > hdr_max_w {
                        let mut job = egui::text::LayoutJob::single_section(
                            hdr_g_full.text().to_owned(),
                            egui::TextFormat::simple(hdr_font, hdr_color),
                        );
                        job.wrap.max_width = hdr_max_w;
                        job.wrap.max_rows = 1;
                        job.wrap.break_anywhere = true;
                        job.wrap.overflow_character = Some('…');
                        layout_calls += 1;
                        measure_p.layout_job(job)
                    } else {
                        hdr_g_full
                    };

                    let needs_scroll = body_g_initial.size().y > max_body_h + 1.0;
                    let scroll_body_w = (box_w - 30.0).max(96.0).floor();
                    let body_galley = if needs_scroll && body_g_initial.size().x > scroll_body_w {
                        layout_calls += 1;
                        measure_p.layout(
                            text_arc.as_ref().to_owned(),
                            FontId::proportional(12.0),
                            body_color,
                            scroll_body_w,
                        )
                    } else {
                        body_g_initial
                    };

                    let footer_label_galley = if needs_scroll {
                        let footer_txt = if crate::i18n::is_en() {
                            format!("{line_count} lines · Scroll")
                        } else {
                            format!("共 {line_count} 行 · 滚轮翻阅")
                        };
                        layout_calls += 1;
                        Some(measure_p.layout_no_wrap(
                            footer_txt,
                            FontId::proportional(11.0),
                            hdr_color,
                        ))
                    } else {
                        None
                    };

                    let footer_h = if needs_scroll { 26.0 } else { 0.0 };
                    let est_body_h = body_galley.size().y.min(max_body_h);
                    let est_box_h = (est_body_h + 52.0 + footer_h).max(58.0);
                    let built = CachedCommentCardLayout {
                        last_used_gen: 0,
                        avatar_author,
                        text: text_arc,
                        hdr_galley,
                        body_galley,
                        footer_label_galley,
                        box_w,
                        est_box_h,
                        footer_h,
                        needs_scroll,
                    };
                    if let Ok(mut g) = layout_cache_arc.lock() {
                        g.insert_card(layout_key, built.clone(), layout_calls);
                    }
                    built
                };
                let box_w = cached.box_w;
                let est_box_h = cached.est_box_h;
                let footer_h = cached.footer_h;
                let needs_scroll = cached.needs_scroll;
                let avatar_author = cached.avatar_author.as_ref();

                let user_offset = self
                    .doc.comments.comment_card_offsets
                    .get(&(cur_sheet_id, key))
                    .copied()
                    .unwrap_or(Vec2::ZERO);
                let mut bx = cell_rect.right() + 12.0;
                if bx + box_w > screen.right() - 8.0 {
                    bx = (cell_rect.left() - box_w - 12.0).max(screen.left() + 8.0);
                }
                let mut by = (cell_rect.top() - 4.0)
                    .clamp(screen.top() + 8.0, (screen.bottom() - est_box_h - 8.0).max(screen.top() + 8.0));

                if user_offset == Vec2::ZERO && !occupied.is_empty() {
                    let mut cand = Rect::from_min_size(egui::pos2(bx, by), Vec2::new(box_w, est_box_h));
                    for _ in 0..8 {
                        if let Some(hit) = occupied.iter().find(|r| r.intersects(cand)) {
                            let next_y = hit.bottom() + 8.0;
                            if next_y + est_box_h <= screen.bottom() - 8.0 {
                                by = next_y;
                                cand = Rect::from_min_size(egui::pos2(bx, by), Vec2::new(box_w, est_box_h));
                                continue;
                            }
                            let alt_x = (cell_rect.left() - box_w - 12.0).max(screen.left() + 8.0);
                            if (alt_x - bx).abs() > 8.0 {
                                bx = alt_x;
                                cand = Rect::from_min_size(egui::pos2(bx, by), Vec2::new(box_w, est_box_h));
                                continue;
                            }
                        }
                        break;
                    }
                } else if user_offset != Vec2::ZERO {
                    bx = (bx + user_offset.x).clamp(screen.left() + 8.0, (screen.right() - box_w - 8.0).max(screen.left() + 8.0));
                    by = (by + user_offset.y).clamp(screen.top() + 8.0, (screen.bottom() - est_box_h - 8.0).max(screen.top() + 8.0));
                }

                let area_id = egui::Id::new(("note_callout_card", cur_sheet_id, slot.mr1, slot.mc1));
                let area_first_frame = egui::AreaState::load(ctx, area_id).is_none();
                let area_resp = egui::Area::new(area_id)
                    .order(egui::Order::Middle)
                    .fixed_pos(egui::pos2(bx, by))
                    .default_size(Vec2::new(box_w, est_box_h))
                    .constrain_to(screen.shrink(4.0))
                    .fade_in(false)
                    .interactable(true)
                    .show(ctx, |ui| {
                        let card_r = crate::tokens::surface::CARD_R;
                        egui::Frame::new()
                            .fill(bg_col)
                            .stroke(Stroke::new(
                                if pal.theme == theme::AppTheme::HighContrast {
                                    1.5_f32
                                } else {
                                    1.0_f32
                                },
                                border_col,
                            ))
                            .corner_radius(egui::CornerRadius::same(card_r))
                            .shadow(ui_kit::card_shadow(
                                pal,
                                crate::tokens::elevation::CARD.0,
                                crate::tokens::elevation::CARD.1,
                            ))
                            .inner_margin(egui::Margin::same(0))
                            .show(ui, |ui| {
                                ui.set_min_width(box_w);
                                ui.set_max_width(box_w);
                                ui.spacing_mut().item_spacing.y = 0.0;
                                // 顶部便签栏（可拖拽微调位置；双击重置位置）
                                let hdr_frame = egui::Frame::new()
                                    .fill(hdr_bg)
                                    .corner_radius(egui::CornerRadius {
                                        nw: card_r,
                                        ne: card_r,
                                        sw: 0,
                                        se: 0,
                                    })
                                    .inner_margin(egui::Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0;
                                            crate::comments_panel::author_avatar_widget(
                                                ui,
                                                avatar_author,
                                                18.0,
                                                pal,
                                            );
                                            let title_resp = ui
                                                .add(
                                                    egui::Label::new(egui::WidgetText::Galley(
                                                        std::sync::Arc::clone(&cached.hdr_galley),
                                                    ))
                                                    .sense(Sense::click_and_drag()),
                                                )
                                                .on_hover_text(tr(
                                                    "拖动可调整便签位置；双击恢复默认位置",
                                                    "Drag to reposition; double-click to reset",
                                                ));
                                            if title_resp.dragged() {
                                                actions.push(CalloutAction::DragOffset(
                                                    cur_sheet_id,
                                                    key,
                                                    title_resp.drag_delta(),
                                                ));
                                            }
                                            if title_resp.double_clicked() {
                                                actions.push(CalloutAction::ResetOffset(cur_sheet_id, key));
                                            }
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                ui.spacing_mut().item_spacing.x = 2.0;
                                                let icon_btn = |ui: &mut egui::Ui,
                                                                tag: &str,
                                                                icon: crate::ui_icons::Icon,
                                                                col: Color32,
                                                                hover_fill: Color32,
                                                                active: Option<bool>,
                                                                tip: &str|
                                                 -> egui::Response {
                                                    let (rect, resp) = ui.allocate_exact_size(
                                                        Vec2::splat(20.0),
                                                        Sense::click(),
                                                    );
                                                    if resp.hovered() {
                                                        ui.ctx().set_cursor_icon(
                                                            egui::CursorIcon::PointingHand,
                                                        );
                                                    }
                                                    let is_on = active == Some(true);
                                                    let hov_t = ui_kit::anim_hover(
                                                        ui.ctx(),
                                                        resp.id.with(tag),
                                                        resp.hovered(),
                                                    );
                                                    let base_bg = if is_on {
                                                        surf.badge_bg
                                                    } else {
                                                        Color32::TRANSPARENT
                                                    };
                                                    let bg = if resp.is_pointer_button_down_on() {
                                                        pal.pressed
                                                    } else {
                                                        ui_kit::lerp_color(base_bg, hover_fill, hov_t)
                                                    };
                                                    if bg != Color32::TRANSPARENT {
                                                        ui.painter().rect_filled(rect, 4.0, bg);
                                                    }
                                                    if (is_on || resp.hovered())
                                                        && pal.theme
                                                            == theme::AppTheme::HighContrast
                                                    {
                                                        ui.painter().rect_stroke(
                                                            rect,
                                                            4.0,
                                                            Stroke::new(1.0_f32, pal.accent),
                                                            egui::StrokeKind::Inside,
                                                        );
                                                    }
                                                    crate::ui_icons::draw_mono(
                                                        ui.painter(),
                                                        Rect::from_center_size(
                                                            rect.center(),
                                                            Vec2::splat(14.0),
                                                        ),
                                                        icon,
                                                        col,
                                                    );
                                                    ui_kit::focus_ring(ui, &resp, rect, 4.0);
                                                    ui_kit::a11y_name(&resp, tip, true, active);
                                                    if resp.hovered() || resp.contains_pointer() {
                                                        resp.on_hover_text(tip)
                                                    } else {
                                                        resp
                                                    }
                                                };
                                                let subtle_hover = pal.hover;
                                                if icon_btn(
                                                    ui,
                                                    "close",
                                                    crate::ui_icons::Icon::Close,
                                                    hdr_color,
                                                    subtle_hover,
                                                    None,
                                                    tr("关闭显示", "Hide comment"),
                                                )
                                                .clicked()
                                                {
                                                    actions.push(CalloutAction::Close(cur_sheet_id, key));
                                                }
                                                if !edit_blocked_now {
                                                    let pin_col = if slot.pinned {
                                                        pal.accent
                                                    } else {
                                                        hdr_color
                                                    };
                                                    if icon_btn(
                                                        ui,
                                                        "pin",
                                                        crate::ui_icons::Icon::Pin,
                                                        pin_col,
                                                        subtle_hover,
                                                        Some(slot.pinned),
                                                        if slot.pinned {
                                                            tr("取消固定显示", "Unpin comment")
                                                        } else {
                                                            tr("固定常显此批注", "Pin comment visible")
                                                        },
                                                    )
                                                    .clicked()
                                                    {
                                                        actions.push(CalloutAction::TogglePin(slot.mr1, slot.mc1));
                                                    }
                                                    if icon_btn(
                                                        ui,
                                                        "edit",
                                                        crate::ui_icons::Icon::RichText,
                                                        hdr_color,
                                                        subtle_hover,
                                                        None,
                                                        tr("编辑批注 (Shift+F2)", "Edit comment (Shift+F2)"),
                                                    )
                                                    .clicked()
                                                    {
                                                        actions.push(CalloutAction::Edit(
                                                            slot.mr1,
                                                            slot.mc1,
                                                            cell_rect.right_top(),
                                                        ));
                                                    }
                                                }
                                                if icon_btn(
                                                    ui,
                                                    "copy",
                                                    crate::ui_icons::Icon::Copy,
                                                    hdr_color,
                                                    subtle_hover,
                                                    None,
                                                    tr("复制批注全文", "Copy comment text"),
                                                )
                                                .clicked()
                                                {
                                                    actions.push(CalloutAction::Copy(
                                                        slot.mr1,
                                                        slot.mc1,
                                                        cached.text.as_ref().to_owned(),
                                                    ));
                                                }
                                            });
                                        });
                                    });
                                let _ = hdr_frame;
                                // 正文区：直接复用缓存 Galley，保持选中复制且稳态帧零重复排版/零克隆
                                let scroll_cmd = if needs_scroll {
                                    self.interaction.callout_scroll_cmds.remove(&(cur_sheet_id, key))
                                } else {
                                    None
                                };
                                egui::Frame::new()
                                    .inner_margin(egui::Margin::symmetric(10, 7))
                                    .show(ui, |ui| {
                                        let mut show_body_label = |ui: &mut egui::Ui| -> Rect {
                                            let body_resp = ui.add(
                                                egui::Label::new(egui::WidgetText::Galley(
                                                    std::sync::Arc::clone(&cached.body_galley),
                                                ))
                                                .selectable(true),
                                            );
                                            if !edit_blocked_now && body_resp.double_clicked() {
                                                actions.push(CalloutAction::Edit(
                                                    slot.mr1,
                                                    slot.mc1,
                                                    cell_rect.right_top(),
                                                ));
                                            }
                                            body_resp.rect
                                        };
                                        if needs_scroll {
                                            ui.scope(|ui| {
                                                let orig_widgets = ui.visuals().widgets.clone();
                                                ui_kit::style_list_scrollbar(ui);
                                                let body_scroll_id = egui::Id::new((
                                                    "note_callout_scroll",
                                                    cur_sheet_id,
                                                    slot.mr1,
                                                    slot.mc1,
                                                ));
                                                let mut sa = egui::ScrollArea::vertical()
                                                    .id_salt(body_scroll_id)
                                                    .min_scrolled_height(max_body_h)
                                                    .max_height(max_body_h)
                                                    .auto_shrink([false, false])
                                                    .scroll_bar_visibility(
                                                        egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                                    );
                                                if scroll_cmd == Some(false) {
                                                    sa = sa.vertical_scroll_offset(0.0);
                                                }
                                                sa.show(ui, |ui| {
                                                    ui.visuals_mut().widgets = orig_widgets;
                                                    let body_rect = show_body_label(ui);
                                                    if scroll_cmd == Some(true) {
                                                        let bottom_sliver = Rect::from_min_size(
                                                            egui::pos2(
                                                                body_rect.left(),
                                                                (body_rect.bottom() - 2.0)
                                                                    .max(body_rect.top()),
                                                            ),
                                                            Vec2::new(2.0, 2.0),
                                                        );
                                                        ui.scroll_to_rect(
                                                            bottom_sliver,
                                                            Some(egui::Align::BOTTOM),
                                                        );
                                                    }
                                                });
                                            });
                                        } else {
                                            show_body_label(ui);
                                        }
                                    });
                                // 超长批注底栏提示：显式告知行数并支持一键回顶/到底或打开大窗编辑
                                if needs_scroll {
                                    let hdr_color_key = hdr_color.to_array();
                                    let foot_frame = egui::Frame::new()
                                        .fill(hdr_bg)
                                        .corner_radius(egui::CornerRadius {
                                            nw: 0,
                                            ne: 0,
                                            sw: card_r,
                                            se: card_r,
                                        })
                                        .inner_margin(egui::Margin::symmetric(8, 2))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                if let Some(fg) = cached.footer_label_galley.as_ref() {
                                                    ui.label(egui::WidgetText::Galley(
                                                        std::sync::Arc::clone(fg),
                                                    ));
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        let foot_btn = |ui: &mut egui::Ui,
                                                                        tag: &'static str,
                                                                        lbl: &str,
                                                                        tip: &str|
                                                         -> egui::Response {
                                                            let g = if let Some(hit) = layout_cache_arc
                                                                .lock()
                                                                .ok()
                                                                .and_then(|g| g.get_footer_btn(tag, hdr_color_key))
                                                            {
                                                                hit
                                                            } else {
                                                                let built = ui.painter().layout_no_wrap(
                                                                    lbl.to_owned(),
                                                                    FontId::proportional(11.0),
                                                                    hdr_color,
                                                                );
                                                                if let Ok(mut g) = layout_cache_arc.lock() {
                                                                    g.insert_footer_btn(
                                                                        tag,
                                                                        hdr_color_key,
                                                                        std::sync::Arc::clone(&built),
                                                                    );
                                                                }
                                                                built
                                                            };
                                                            let (r, resp) = ui.allocate_exact_size(
                                                                Vec2::new(g.size().x + 8.0, 18.0),
                                                                Sense::click(),
                                                            );
                                                            if resp.hovered() {
                                                                ui.ctx().set_cursor_icon(
                                                                    egui::CursorIcon::PointingHand,
                                                                );
                                                            }
                                                            let hov_t = ui_kit::anim_hover(
                                                                ui.ctx(),
                                                                resp.id.with(tag),
                                                                resp.hovered(),
                                                            );
                                                            let hov_bg = pal.hover;
                                                            let bg = ui_kit::lerp_color(
                                                                Color32::TRANSPARENT,
                                                                hov_bg,
                                                                hov_t,
                                                            );
                                                            if bg != Color32::TRANSPARENT {
                                                                ui.painter().rect_filled(r, 3.0, bg);
                                                            }
                                                            if resp.hovered()
                                                                && pal.theme
                                                                    == theme::AppTheme::HighContrast
                                                            {
                                                                ui.painter().rect_stroke(
                                                                    r,
                                                                    3.0,
                                                                    Stroke::new(1.0_f32, pal.accent),
                                                                    egui::StrokeKind::Inside,
                                                                );
                                                            }
                                                            let tp = egui::Align2::CENTER_CENTER
                                                                .anchor_size(r.center(), g.size())
                                                                .min;
                                                            ui.painter().galley(tp, g, hdr_color);
                                                            ui_kit::focus_ring(ui, &resp, r, 3.0);
                                                            ui_kit::a11y_name(&resp, tip, true, None);
                                                            if resp.hovered()
                                                                || resp.contains_pointer()
                                                            {
                                                                resp.on_hover_text(tip)
                                                            } else {
                                                                resp
                                                            }
                                                        };
                                                        if !edit_blocked_now
                                                            && foot_btn(
                                                                ui,
                                                                "big",
                                                                tr("大窗", "Expand"),
                                                                tr(
                                                                    "打开可查找、可缩放的批注窗口",
                                                                    "Open resizable comment editor",
                                                                ),
                                                            )
                                                            .clicked()
                                                        {
                                                            actions.push(CalloutAction::Edit(
                                                                slot.mr1,
                                                                slot.mc1,
                                                                cell_rect.right_top(),
                                                            ));
                                                        }
                                                        if foot_btn(
                                                            ui,
                                                            "bot",
                                                            tr("底部", "Bottom"),
                                                            tr("跳到批注末尾", "Jump to bottom"),
                                                        )
                                                        .clicked()
                                                        {
                                                            actions.push(CalloutAction::ScrollJump(
                                                                cur_sheet_id,
                                                                key,
                                                                true,
                                                            ));
                                                        }
                                                        if foot_btn(
                                                            ui,
                                                            "top",
                                                            tr("顶部", "Top"),
                                                            tr("回到批注开头", "Jump to top"),
                                                        )
                                                        .clicked()
                                                        {
                                                            actions.push(CalloutAction::ScrollJump(
                                                                cur_sheet_id,
                                                                key,
                                                                false,
                                                            ));
                                                        }
                                                    },
                                                );
                                            });
                                        });
                                    let fr = foot_frame.response.rect;
                                    ui.painter().hline(
                                        (fr.left() + 1.0)..=(fr.right() - 1.0),
                                        fr.top().round() + 0.5,
                                        Stroke::new(1.0_f32, border_col),
                                    );
                                }
                            });
                    });

                let actual_rect = area_resp.response.rect;
                occupied.push(actual_rect);
                if !readonly {
                    self.interaction.last_comment_callout_rects.push(actual_rect);
                }

                // egui::Area 首帧会进入不可见的 sizing_pass 测量真实尺寸；
                // 首帧按测得的 actual_rect 在浮签自己的图层补绘，避免闪烁。
                if area_first_frame {
                    let preview_p = ctx.layer_painter(area_resp.response.layer_id);
                    let card_r = crate::tokens::surface::CARD_R;
                    let card_r_f = f32::from(card_r);
                    let card_sh = ui_kit::card_shadow(
                        pal,
                        crate::tokens::elevation::CARD.0,
                        crate::tokens::elevation::CARD.1,
                    );
                    if card_sh != egui::epaint::Shadow::NONE {
                        preview_p.add(card_sh.as_shape(actual_rect, egui::CornerRadius::same(card_r)));
                    }
                    let card_p = preview_p.with_clip_rect(actual_rect.expand(2.0));
                    card_p.rect_filled(actual_rect, card_r_f, bg_col);
                    let hdr_rect = Rect::from_min_max(
                        actual_rect.min,
                        egui::pos2(actual_rect.right(), (actual_rect.top() + 28.0).min(actual_rect.bottom())),
                    );
                    card_p.rect_filled(
                        hdr_rect,
                        egui::CornerRadius {
                            nw: card_r,
                            ne: card_r,
                            sw: 0,
                            se: 0,
                        },
                        hdr_bg,
                    );
                    card_p.rect_stroke(
                        actual_rect,
                        card_r_f,
                        Stroke::new(
                            if pal.theme == theme::AppTheme::HighContrast { 1.5_f32 } else { 1.0_f32 },
                            border_col,
                        ),
                        egui::StrokeKind::Inside,
                    );
                    crate::comments_panel::paint_author_avatar(
                        ctx,
                        &card_p,
                        egui::pos2(actual_rect.left() + 17.0, hdr_rect.center().y),
                        18.0,
                        avatar_author,
                        pal,
                    );
                    card_p.galley(
                        egui::pos2(
                            actual_rect.left() + 31.0,
                            hdr_rect.center().y - cached.hdr_galley.size().y * 0.5,
                        ),
                        std::sync::Arc::clone(&cached.hdr_galley),
                        hdr_color,
                    );
                    let body_clip = Rect::from_min_max(
                        egui::pos2(actual_rect.left() + 8.0, hdr_rect.bottom() + 2.0),
                        egui::pos2(actual_rect.right() - 8.0, (actual_rect.bottom() - 4.0 - footer_h).max(hdr_rect.bottom())),
                    );
                    if body_clip.is_positive() {
                        preview_p.with_clip_rect(body_clip).galley(
                            egui::pos2(actual_rect.left() + 10.0, hdr_rect.bottom() + 6.0),
                            std::sync::Arc::clone(&cached.body_galley),
                            body_color,
                        );
                    }
                }

                if slot.ephemeral {
                    if let Some(p) = ctx.input(|i| i.pointer.hover_pos()) {
                        if actual_rect.expand(6.0).contains(p) {
                            hovered_card_key = Some(key);
                        }
                    }
                }

                // 绘制指向单元格右上角锚点的 1px 引导线
                let anchor_pt = egui::pos2(
                    cell_rect.right().clamp(clip_rect.left(), clip_rect.right()),
                    cell_rect.top().clamp(clip_rect.top(), clip_rect.bottom()),
                );
                let target_pt = if actual_rect.left() >= anchor_pt.x {
                    egui::pos2(
                        actual_rect.left(),
                        (actual_rect.top() + 12.0).min(actual_rect.bottom() - 4.0),
                    )
                } else if actual_rect.right() <= anchor_pt.x {
                    egui::pos2(
                        actual_rect.right(),
                        (actual_rect.top() + 12.0).min(actual_rect.bottom() - 4.0),
                    )
                } else {
                    egui::pos2(actual_rect.center().x, actual_rect.top())
                };
                leader_p.line_segment([anchor_pt, target_pt], Stroke::new(1.0_f32, border_col));
            }

            if let Some(hk) = hovered_card_key {
                self.interaction.note_hover_hold = Some((cur_sheet_id, hk, std::time::Instant::now()));
            }
            for act in actions {
                match act {
                    CalloutAction::Copy(cr, cc, txt) => {
                        ctx.copy_text(txt);
                        self.status = format!("已复制 {} 的批注", cell_name(cr, cc));
                    }
                    CalloutAction::Edit(cr, cc, anchor) => {
                        // Commit before selecting the callout: the editor restores
                        // its own active cell even when both notes are on this sheet.
                        if readonly || cur_sheet_id != self.wb.sheet(self.sheet_idx).identity
                            || !self.finish_edit_for_sheet_command()
                            || self.note_anchor(cr, cc) != (cr, cc)
                        {
                            return;
                        }
                        let sh = self.wb.sheet(self.sheet_idx);
                        let key = sheetcore::model::CellRef::new(cr, cc);
                        if !sh.notes.contains_key(&key) && !sh.threads.contains_key(&key) {
                            return;
                        }
                        if !self.select_grid_command_cell((cr, cc)) {
                            return;
                        }
                        self.interaction.note_hover_hold = None;
                        self.open_note_editor_at(Some(ctx), Some(anchor));
                    }
                    CalloutAction::TogglePin(cr, cc) => {
                        self.toggle_pin_comment(self.sheet_idx, cr, cc);
                        ctx.request_repaint();
                    }
                    CalloutAction::Close(sid, k) => {
                        self.close_comment_callout(ctx, sid, k, readonly);
                    }
                    CalloutAction::DragOffset(sid, k, delta) => {
                        let e = self.doc.comments.comment_card_offsets.entry((sid, k)).or_insert(Vec2::ZERO);
                        *e += delta;
                        ctx.request_repaint();
                    }
                    CalloutAction::ResetOffset(sid, k) => {
                        self.doc.comments.comment_card_offsets.remove(&(sid, k));
                        ctx.request_repaint();
                    }
                    CalloutAction::ScrollJump(sid, k, to_bottom) => {
                        self.interaction.callout_scroll_cmds.insert((sid, k), to_bottom);
                        ctx.request_repaint();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::CellRef;
    use sheetcore::notes::{new_ooxml_guid, Note, ThreadEntry, ThreadedComment};

    fn make_thread(r: u32, c: u32, author: &str, text: &str) -> ThreadedComment {
        ThreadedComment {
            r,
            c,
            resolved: false,
            entries: vec![ThreadEntry {
                id: new_ooxml_guid(),
                author: author.into(),
                timestamp: "2026-12-06T08:00:00Z".into(),
                text: text.into(),
            }],
        }
    }

    fn cache_builds(ctx: &egui::Context) -> u64 {
        let id = egui::Id::new(SHOW_ALL_COMMENTS_CACHE_ID);
        ctx.data(|d| {
            d.get_temp::<ShowAllCommentKeysCache>(id)
                .map_or(0, |e| e.builds)
        })
    }

    #[test]
    fn selection_has_comment_matches_comment_keys_in_sel_including_merges() {
        let _env = crate::test_env::TestEnv::new("comments-sel-has-equiv");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        {
            let sh = app.wb.sheet_mut(0);
            sh.notes.insert(
                CellRef::new(2, 2),
                Note { r: 2, c: 2, text: "普通批注".into(), author: "甲".into() },
            );
            sh.threads.insert(
                CellRef::new(5, 4),
                make_thread(5, 4, "乙", "普通线程"),
            );
            sh.merges.push((10, 1, 12, 3));
            sh.notes.insert(
                CellRef::new(10, 1),
                Note { r: 10, c: 1, text: "合并格批注".into(), author: "丙".into() },
            );
            sh.merges.push((20, 1, 22, 3));
            sh.threads.insert(
                CellRef::new(20, 1),
                make_thread(20, 1, "丁", "合并格线程"),
            );
            sh.merges.push((30, 1, 32, 3));
        }

        let cases: &[((u32, u32), (u32, u32), Vec<(u32, u32, u32, u32)>, bool)] = &[
            ((0, 0), (0, 0), vec![], false),
            ((2, 2), (2, 2), vec![], true),
            ((5, 4), (5, 4), vec![], true),
            ((10, 1), (10, 1), vec![], true),
            ((11, 2), (11, 2), vec![], true),
            ((12, 3), (12, 3), vec![], true),
            ((22, 3), (22, 3), vec![], true),
            ((31, 2), (31, 2), vec![], false),
            ((12, 3), (15, 5), vec![], true),
            ((6, 0), (9, 5), vec![], false),
            ((0, 0), (0, 0), vec![(11, 2, 11, 2)], true),
            ((0, 0), (0, 0), vec![(31, 2, 31, 2)], false),
            ((0, 0), (1, 1), vec![(21, 2, 23, 4)], true),
        ];

        for &(sel, sel_end, ref extra, want) in cases {
            app.sel = sel;
            app.sel_end = sel_end;
            app.doc.view.extra_sel = extra.clone();
            let fast = app.selection_has_comment();
            let ref_has = !app.comment_keys_in_sel().is_empty();
            assert_eq!(
                fast, ref_has,
                "sel={sel:?}..={sel_end:?} extra={extra:?} 应与 !comment_keys_in_sel().is_empty() 严格一致"
            );
            assert_eq!(fast, want, "sel={sel:?}..={sel_end:?} extra={extra:?}");
        }
    }

    #[test]
    fn show_all_comments_cache_hits_and_invalidates() {
        let _env = crate::test_env::TestEnv::new("comments-show-all-cache");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        {
            let sh = app.wb.sheet_mut(0);
            for r in 1..=120u32 {
                sh.notes.insert(
                    CellRef::new(r, 1),
                    Note { r, c: 1, text: format!("N{r}"), author: "A".into() },
                );
            }
            for r in 1..=40u32 {
                sh.threads
                    .insert(CellRef::new(r, 2), make_thread(r, 2, "B", &format!("T{r}")));
            }
            // 同格重叠 note + thread，验证去重顺序与 sheet_comment_keys 一致
            sh.threads
                .insert(CellRef::new(1, 1), make_thread(1, 1, "B", "Overlap"));
        }

        let k1 = app.cached_show_all_comment_keys(&ctx);
        assert_eq!(cache_builds(&ctx), 1);
        assert_eq!(k1.len(), SHOW_ALL_COMMENTS_CAP);
        assert_eq!(k1.as_ref(), &app.sheet_comment_keys(0)[..SHOW_ALL_COMMENTS_CAP]);

        // 稳态重复帧：命中缓存，返回同一 Arc 且 builds 不增
        let k2 = app.cached_show_all_comment_keys(&ctx);
        assert!(std::sync::Arc::ptr_eq(&k1, &k2));
        assert_eq!(cache_builds(&ctx), 1);

        // doc_gen 变化 -> 失效重建
        app.doc_gen = app.doc_gen.wrapping_add(1);
        let _ = app.cached_show_all_comment_keys(&ctx);
        assert_eq!(cache_builds(&ctx), 2);

        // wb_epoch 变化 -> 失效重建
        app.workspace.wb_epoch = app.workspace.wb_epoch.wrapping_add(1);
        let _ = app.cached_show_all_comment_keys(&ctx);
        assert_eq!(cache_builds(&ctx), 3);

        // 新增批注（notes.len 变化）-> 失效重建并反映最新首位坐标
        app.wb.sheet_mut(0).notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, text: "First".into(), author: "A".into() },
        );
        let k4 = app.cached_show_all_comment_keys(&ctx);
        assert_eq!(cache_builds(&ctx), 4);
        assert_eq!(k4[0], (0, 0));

        // 新增线程（threads.len 变化）-> 失效重建
        app.wb
            .sheet_mut(0)
            .threads
            .insert(CellRef::new(0, 1), make_thread(0, 1, "B", "Second"));
        let k5 = app.cached_show_all_comment_keys(&ctx);
        assert_eq!(cache_builds(&ctx), 5);
        assert_eq!(k5[1], (0, 1));

        // 切换工作表（sheet.identity 变化）-> 失效重建
        app.wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
        app.sheet_idx = 1;
        let k6 = app.cached_show_all_comment_keys(&ctx);
        assert_eq!(cache_builds(&ctx), 6);
        assert!(k6.is_empty());

        // doc_uid 变化 -> 失效重建
        app.doc_uid = app.doc_uid.wrapping_add(1);
        let _ = app.cached_show_all_comment_keys(&ctx);
        assert_eq!(cache_builds(&ctx), 7);
    }

    fn layout_cache_stats(ctx: &egui::Context) -> (u64, u64, usize) {
        let id = egui::Id::new(COMMENT_LAYOUT_CACHE_ID);
        ctx.data(|d| {
            d.get_temp::<std::sync::Arc<std::sync::Mutex<CommentCalloutLayoutCache>>>(id)
                .and_then(|arc| {
                    arc.lock()
                        .ok()
                        .map(|g| (g.resolves, g.layouts, g.entries.len()))
                })
                .unwrap_or((0, 0, 0))
        })
    }

    #[test]
    fn comment_callout_culls_offscreen_before_resolve_and_caches_layout() {
        let _env = crate::test_env::TestEnv::new("comments-cull-and-layout-cache");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.show_all_comments = true;

        // 1) 全为离屏批注（第 500..540 行）：应先做视口裁剪，零 resolve/克隆/排版
        {
            let sh = app.wb.sheet_mut(0);
            for r in 500..540u32 {
                sh.notes.insert(
                    CellRef::new(r, 0),
                    Note {
                        r,
                        c: 0,
                        text: format!("离屏批注正文 {r}"),
                        author: "离屏作者".into(),
                    },
                );
            }
        }
        let run_pane = |app: &mut SheetApp, ctx: &egui::Context, size: egui::Vec2| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
                },
            )
        };
        let screen_1200 = egui::vec2(1200.0, 760.0);
        for _ in 0..3 {
            let _ = run_pane(&mut app, &ctx, screen_1200);
        }
        assert!(app.interaction.last_comment_callout_rects.is_empty(), "离屏批注不应绘制卡片");
        assert_eq!(
            layout_cache_stats(&ctx),
            (0, 0, 0),
            "离屏批注必须在 resolve/克隆/排版之前就被视口裁剪拦截"
        );

        // 2) 插入 1 张可见短批注 + 1 张可见长滚动批注：冷帧仅做必要排版，稳态帧零重复 resolve 与排版
        let long_body = (1..=30)
            .map(|i| format!("第 {i:02} 行：这是一段用于触发长批注滚动条与底栏缓存的财务复核说明文本。"))
            .collect::<Vec<_>>()
            .join("\n");
        {
            let sh = app.wb.sheet_mut(0);
            sh.notes.insert(
                CellRef::new(0, 0),
                Note {
                    r: 0,
                    c: 0,
                    text: "短批注内容".into(),
                    author: "甲".into(),
                },
            );
            sh.notes.insert(
                CellRef::new(2, 0),
                Note {
                    r: 2,
                    c: 0,
                    text: long_body,
                    author: "乙".into(),
                },
            );
        }
        let _ = run_pane(&mut app, &ctx, screen_1200);
        assert_eq!(app.interaction.last_comment_callout_rects.len(), 2, "应仅渲染 2 张可见批注卡");
        let (res_cold, lay_cold, entries_cold) = layout_cache_stats(&ctx);
        assert_eq!(res_cold, 2, "仅 2 张可见卡片应触发 resolve（40 张离屏卡片保持零 resolve）");
        assert_eq!(entries_cold, 2);
        assert!(lay_cold > 0);

        // 连续 4 帧稳态渲染：resolves 与 layouts 必须严格零增长
        for _ in 0..4 {
            let _ = run_pane(&mut app, &ctx, screen_1200);
            assert_eq!(app.interaction.last_comment_callout_rects.len(), 2);
        }
        let (res_steady, lay_steady, _) = layout_cache_stats(&ctx);
        assert_eq!(res_steady, res_cold, "稳态帧命中缓存后不得重复 resolve/克隆");
        assert_eq!(lay_steady, lay_cold, "稳态帧命中缓存后不得重复执行文本排版测量");

        // 3) 正文变更 -> 仅受影响卡片失效重建
        app.wb
            .sheet_mut(0)
            .notes
            .get_mut(&CellRef::new(0, 0))
            .unwrap()
            .text = "短批注已修订".into();
        let _ = run_pane(&mut app, &ctx, screen_1200);
        let (res_after_edit, lay_after_edit, _) = layout_cache_stats(&ctx);
        assert_eq!(res_after_edit, res_steady + 1, "修改单格批注正文应仅重建该卡片");
        assert!(lay_after_edit > lay_steady);

        // 4) 缩放变更 -> 失效重建
        app.doc.view.zoom = 1.25;
        let _ = run_pane(&mut app, &ctx, screen_1200);
        let (res_after_zoom, lay_after_zoom, _) = layout_cache_stats(&ctx);
        assert_eq!(res_after_zoom, res_after_edit + 2, "缩放变更应使 2 张可见卡片缓存失效");
        assert!(lay_after_zoom > lay_after_edit);

        // 5) 视口宽裕缩放不抖动缓存；缩窄至改变 max_card_w 时正确失效重建
        let screen_1100 = egui::vec2(1100.0, 760.0);
        let _ = run_pane(&mut app, &ctx, screen_1100);
        assert_eq!(
            layout_cache_stats(&ctx).0,
            res_after_zoom,
            "宽屏微调不改变 max_card_w 时应继续命中缓存"
        );
        let screen_narrow = egui::vec2(290.0, 760.0);
        let _ = run_pane(&mut app, &ctx, screen_narrow);
        let (res_after_width, lay_after_width, _) = layout_cache_stats(&ctx);
        assert_eq!(res_after_width, res_after_zoom + 2, "缩窄视口改变 max_card_w 应使卡片缓存失效");
        assert!(lay_after_width > lay_after_zoom);

        // 6) FontAtlasId 变更（替换字体定义触发新图集）-> 整表缓存清空重建
        let mut defs = ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone());
        let fam = defs.families[&egui::FontFamily::Proportional].clone();
        defs.families
            .insert(egui::FontFamily::Name("comment-cache-atlas-test".into()), fam);
        ctx.set_fonts(defs);
        let _ = run_pane(&mut app, &ctx, screen_narrow);
        let (res_after_atlas, lay_after_atlas, entries_after_atlas) = layout_cache_stats(&ctx);
        assert_eq!(res_after_atlas, res_after_width + 2, "字体图集切换应清空并重建 2 张可见卡片");
        assert!(lay_after_atlas > lay_after_width);
        assert_eq!(entries_after_atlas, 2, "字体图集切换后旧缓存项应已清空");

        // 7) M9 容量上限约束：写入超过 COMMENT_LAYOUT_CACHE_CAP 项后仍严格收敛在上限内
        let cache_arc = comment_layout_cache(&ctx);
        {
            let mut guard = cache_arc.lock().unwrap();
            let sample = guard.entries.values().next().unwrap().clone();
            let base_key = *guard.entries.keys().next().unwrap();
            for i in 0..(COMMENT_LAYOUT_CACHE_CAP as u32 + 40) {
                let mut k = base_key;
                k.row = 10_000 + i;
                guard.frame_gen = guard.frame_gen.wrapping_add(1);
                guard.insert_card(k, sample.clone(), 0);
            }
            assert!(
                guard.entries.len() <= COMMENT_LAYOUT_CACHE_CAP,
                "批注排版缓存必须严格受限于 COMMENT_LAYOUT_CACHE_CAP={COMMENT_LAYOUT_CACHE_CAP}，实际={}",
                guard.entries.len()
            );
        }
    }
}
