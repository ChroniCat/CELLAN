use super::*;

const SHOW_ALL_COMMENTS_CAP: usize = 64;
const SHOW_ALL_COMMENTS_CACHE_ID: &str = "grid_show_all_comment_keys_cache";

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
    builds: u64,
}

impl SheetApp {
    /// 缓存当前工作表「显示全部批注」模式下已排序去重的前 64 个批注坐标，避免 60fps 稳态帧重复全表收集与排序。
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
        let mut keys = self.sheet_comment_keys(self.sheet_idx);
        keys.truncate(SHOW_ALL_COMMENTS_CAP);
        let arc: std::sync::Arc<[(u32, u32)]> = std::sync::Arc::from(keys);
        ctx.data_mut(|d| {
            let prev_builds = d
                .get_temp::<ShowAllCommentKeysCache>(id)
                .map_or(0, |e| e.builds);
            d.insert_temp(
                id,
                ShowAllCommentKeysCache {
                    key: cache_key,
                    keys: std::sync::Arc::clone(&arc),
                    builds: prev_builds.saturating_add(1),
                },
            );
        });
        arc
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
                let keys = self.cached_show_all_comment_keys(ctx);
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
            if right > clip_l && left < clip_r && bottom > clip_t && top < clip_b {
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
        let has_any_comments = has_notes
            || if readonly {
                self.doc.compare.compare.as_ref().is_some_and(|(w, s, _)| !w.sheet(*s).threads.is_empty())
            } else {
                !self.wb.sheet(self.sheet_idx).threads.is_empty()
            };
        if has_any_comments && !self.chrome.dialog_modal && self.interaction.ctx_menu.is_none() && self.dialogs.note.note_edit.is_none() {
            struct CalloutCard {
                mr1: u32,
                mc1: u32,
                mr2: u32,
                mc2: u32,
                author: String,
                text: String,
                is_thread: bool,
                resolved: bool,
                reply_count: usize,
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

            let cur_sheet_id = if readonly {
                self.doc.compare.compare.as_ref().map(|(w, s, _)| w.sheet(*s).identity).unwrap_or(0)
            } else {
                self.wb.sheet(self.sheet_idx).identity
            };

            let resolve_card = |hr: u32, hc: u32, ephemeral: bool| -> Option<CalloutCard> {
                let sh_ref = if readonly {
                    self.doc.compare.compare.as_ref().map(|(w, s, _)| w.sheet(*s))?
                } else {
                    self.wb.sheet(self.sheet_idx)
                };
                let (mr1, mc1, mr2, mc2) = sh_ref.merge_at(hr, hc).unwrap_or((hr, hc, hr, hc));
                let key = sheetcore::model::CellRef::new(mr1, mc1);
                let pinned = !readonly && self.doc.comments.pinned_comments.contains(&(sh_ref.identity, key));
                if let Some(tc) = sh_ref.threads.get(&key) {
                    return Some(CalloutCard {
                        mr1,
                        mc1,
                        mr2,
                        mc2,
                        author: tc.root_author().to_string(),
                        text: tc.summary_text(),
                        is_thread: true,
                        resolved: tc.resolved,
                        reply_count: tc.entries.len(),
                        pinned,
                        ephemeral,
                    });
                }
                let n = sh_ref.notes.get(&key)?;
                Some(CalloutCard {
                    mr1,
                    mc1,
                    mr2,
                    mc2,
                    author: n.author.clone(),
                    text: n.text.clone(),
                    is_thread: false,
                    resolved: false,
                    reply_count: 0,
                    pinned,
                    ephemeral,
                })
            };

            let mut cards: Vec<CalloutCard> = Vec::new();
            let mut seen_keys = std::collections::HashSet::new();
            if self.app.show_all_comments && !readonly {
                let keys = self.cached_show_all_comment_keys(ctx);
                for &(kr, kc) in keys.iter() {
                    if let Some(card) = resolve_card(kr, kc, false) {
                        let card_key = sheetcore::model::CellRef::new(card.mr1, card.mc1);
                        if self
                            .doc
                            .comments
                            .hidden_in_show_all
                            .contains(&(cur_sheet_id, card_key))
                        {
                            continue;
                        }
                        if seen_keys.insert((card.mr1, card.mc1)) {
                            cards.push(card);
                        }
                    }
                }
            } else {
                // 1) 单格固定常显批注
                if !readonly && !self.doc.comments.pinned_comments.is_empty() {
                    let mut pin_keys: Vec<(u32, u32)> = self
                        .doc.comments.pinned_comments
                        .iter()
                        .filter(|&&(sid, _)| sid == cur_sheet_id)
                        .map(|&(_, k)| (k.row, k.col))
                        .collect();
                    pin_keys.sort_unstable();
                    for (kr, kc) in pin_keys.into_iter().take(32) {
                        if let Some(card) = resolve_card(kr, kc, false) {
                            if seen_keys.insert((card.mr1, card.mc1)) {
                                cards.push(card);
                            }
                        }
                    }
                }
                // 2) 动态悬停（含 360ms 移出宽限，便于鼠标跨缝滑入卡片滚轮翻阅/复制/点击编辑）
                let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
                let raw_hovered_cell_card = resp
                    .hover_pos()
                    .filter(|pos| pos.x > origin.x + head_w && pos.y > origin.y + hh)
                    .and_then(|pos| resolve_card(view.y.index_at(pos.y), view.x.index_at(pos.x), true));
                let hovered_cell_card = match raw_hovered_cell_card {
                    Some(hc)
                        if self.interaction.dismissed_hover_comment
                            == Some((cur_sheet_id, sheetcore::model::CellRef::new(hc.mr1, hc.mc1))) =>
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
                let mut dynamic_card: Option<CalloutCard> = None;
                if let Some(hc) = hovered_cell_card {
                    self.interaction.note_hover_hold = Some((
                        cur_sheet_id,
                        sheetcore::model::CellRef::new(hc.mr1, hc.mc1),
                        now,
                    ));
                    dynamic_card = Some(hc);
                } else if let Some((hold_sid, hold_key, last_at)) = self.interaction.note_hover_hold {
                    if hold_sid == cur_sheet_id
                        && pointer_pos.is_some()
                        && now.saturating_duration_since(last_at)
                            <= std::time::Duration::from_millis(360)
                    {
                        if let Some(hc) = resolve_card(hold_key.row, hold_key.col, true) {
                            dynamic_card = Some(hc);
                            ctx.request_repaint_after(std::time::Duration::from_millis(45));
                        } else {
                            self.interaction.note_hover_hold = None;
                        }
                    } else {
                        self.interaction.note_hover_hold = None;
                    }
                }
                // 3) 若无悬停批注，按偏好自动展开当前选中格批注
                if dynamic_card.is_none()
                    && !readonly
                    && self.editing.is_none()
                    && self.app.auto_show_selected_comment
                    && sel_anchor.map_or(true, |a| {
                        self.interaction.dismissed_selected_comment != Some((cur_sheet_id, a))
                    })
                {
                    dynamic_card = resolve_card(self.sel.0, self.sel.1, true);
                }
                if let Some(dc) = dynamic_card {
                    if seen_keys.insert((dc.mr1, dc.mc1)) {
                        cards.push(dc);
                    }
                }
            }

            let multi_mode = cards.len() > 1;
            let screen = ctx.screen_rect();
            let pal = theme::palette();
            let body_color = pal.text;
            let mut occupied: Vec<Rect> = Vec::with_capacity(cards.len());
            let mut actions: Vec<CalloutAction> = Vec::new();
            let mut hovered_card_key: Option<sheetcore::model::CellRef> = None;
            let edit_blocked_now = readonly || self.is_edit_blocked();

            for card in cards {
                let Some((cell_rect, clip_rect)) =
                    cell_screen_bounds(card.mr1, card.mc1, card.mr2, card.mc2)
                else {
                    continue;
                };
                let key = sheetcore::model::CellRef::new(card.mr1, card.mc1);
                let tr = crate::i18n::pick;
                let avatar_author = if card.author.trim().is_empty() {
                    "CELLAN"
                } else {
                    card.author.trim()
                };
                let mut hdr = if card.author.trim().is_empty() {
                    cell_name(card.mr1, card.mc1)
                } else {
                    format!("{} · {}", cell_name(card.mr1, card.mc1), card.author.trim())
                };
                if card.reply_count > 1 {
                    hdr.push_str(&format!(" ({})", card.reply_count));
                }
                if card.resolved {
                    hdr.push_str(tr(" [已解决]", " [Resolved]"));
                }
                let card_kind = if card.is_thread && card.resolved {
                    crate::comments_panel::CommentCardKind::ThreadedResolved
                } else if card.is_thread {
                    crate::comments_panel::CommentCardKind::ThreadedOpen
                } else {
                    crate::comments_panel::CommentCardKind::LegacyNote
                };
                let surf = crate::comments_panel::comment_surface_palette(pal, card_kind);
                let (bg_col, hdr_bg, border_col, hdr_color) =
                    (surf.body_bg, surf.header_bg, surf.border, surf.header_fg);
                let line_count = card.text.split('\n').count().max(1);
                let is_long_card = line_count > 10 || card.text.chars().count() > 260;
                let screen_max_w = (screen.width() - 32.0).max(220.0);
                let max_card_w = if multi_mode {
                    320.0f32.min(screen_max_w)
                } else if is_long_card {
                    440.0f32.min(screen_max_w)
                } else {
                    380.0f32.min(screen_max_w)
                };
                let min_card_w = (if edit_blocked_now { 200.0f32 } else { 236.0f32 }).min(max_card_w);
                let screen_body_cap = (screen.height() - 108.0).max(110.0);
                let max_body_h = if multi_mode {
                    (screen.height() * 0.30).clamp(150.0, 240.0).min(screen_body_cap)
                } else {
                    (screen.height() * 0.48).clamp(200.0, 420.0).min(screen_body_cap)
                };
                // 浮签和引线属于工作表，不能覆盖查找栏等非模态前景窗口。
                let callout_order = egui::Order::Middle;
                let measure_p = ctx.layer_painter(egui::LayerId::new(
                    callout_order,
                    egui::Id::new("note_callout_leader_layer"),
                ));
                let body_g_initial = measure_p.layout(
                    card.text.clone(),
                    FontId::proportional(12.0),
                    body_color,
                    (max_card_w - 22.0).max(120.0),
                );
                let hdr_g = measure_p.layout_no_wrap(
                    hdr.clone(),
                    ui_kit::medium_in(ctx, 12.0),
                    hdr_color,
                );
                // 预留头像(22px) + 右侧 14px 图标按钮组(编辑态 4×22px，只读态 2×22px)与左右内边距
                let toolbar_extra = if edit_blocked_now { 88.0 } else { 134.0 };
                let box_w = (hdr_g.size().x + toolbar_extra)
                    .max(body_g_initial.size().x + 26.0)
                    .clamp(min_card_w, max_card_w);
                let body_g_fit = measure_p.layout(
                    card.text.clone(),
                    FontId::proportional(12.0),
                    body_color,
                    (box_w - 20.0).max(100.0),
                );
                let needs_scroll = body_g_fit.size().y > max_body_h + 1.0;
                let body_g = if needs_scroll {
                    measure_p.layout(
                        card.text.clone(),
                        FontId::proportional(12.0),
                        body_color,
                        (box_w - 30.0).max(96.0),
                    )
                } else {
                    body_g_fit
                };
                let footer_h = if needs_scroll { 26.0 } else { 0.0 };
                let est_body_h = body_g.size().y.min(max_body_h);
                let est_box_h = (est_body_h + 52.0 + footer_h).max(58.0);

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

                let area_id = egui::Id::new(("note_callout_card", cur_sheet_id, card.mr1, card.mc1));
                let area_first_frame = egui::AreaState::load(ctx, area_id).is_none();
                let area_resp = egui::Area::new(area_id)
                    .order(callout_order)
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
                                                    egui::Label::new(
                                                        egui::RichText::new(&hdr)
                                                            .font(ui_kit::medium_in(ctx, 12.0))
                                                            .color(hdr_color),
                                                    )
                                                    .truncate()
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
                                                    let pin_col = if card.pinned {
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
                                                        Some(card.pinned),
                                                        if card.pinned {
                                                            tr("取消固定显示", "Unpin comment")
                                                        } else {
                                                            tr("固定常显此批注", "Pin comment visible")
                                                        },
                                                    )
                                                    .clicked()
                                                    {
                                                        actions.push(CalloutAction::TogglePin(card.mr1, card.mc1));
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
                                                            card.mr1,
                                                            card.mc1,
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
                                                        card.mr1,
                                                        card.mc1,
                                                        card.text.clone(),
                                                    ));
                                                }
                                            });
                                        });
                                    });
                                let _ = hdr_frame;
                                // 正文区：支持选中复制；超长内容启用随视口自适应上限与清晰暖色调常驻滚动条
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
                                                egui::Label::new(
                                                    egui::RichText::new(&card.text)
                                                        .size(12.0)
                                                        .color(body_color),
                                                )
                                                .selectable(true)
                                                .wrap(),
                                            );
                                            if !edit_blocked_now && body_resp.double_clicked() {
                                                actions.push(CalloutAction::Edit(
                                                    card.mr1,
                                                    card.mc1,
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
                                                    card.mr1,
                                                    card.mc1,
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
                                                ui.label(
                                                    egui::RichText::new(if crate::i18n::is_en() {
                                                        format!("{line_count} lines · Scroll")
                                                    } else {
                                                        format!("共 {line_count} 行 · 滚轮翻阅")
                                                    })
                                                    .size(11.0)
                                                    .color(hdr_color),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        let foot_btn = |ui: &mut egui::Ui,
                                                                        tag: &str,
                                                                        lbl: &str,
                                                                        tip: &str|
                                                         -> egui::Response {
                                                            let g = ui.painter().layout_no_wrap(
                                                                lbl.to_owned(),
                                                                FontId::proportional(11.0),
                                                                hdr_color,
                                                            );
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
                                                                card.mr1,
                                                                card.mc1,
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
                // 首帧直接用测得的 actual_rect 在同一前景层补绘卡片本体，彻底消除 1 帧闪烁并保证首帧即刻可见。
                if area_first_frame {
                    let card_r = crate::tokens::surface::CARD_R;
                    let card_r_f = f32::from(card_r);
                    let card_sh = ui_kit::card_shadow(
                        pal,
                        crate::tokens::elevation::CARD.0,
                        crate::tokens::elevation::CARD.1,
                    );
                    if card_sh != egui::epaint::Shadow::NONE {
                        measure_p.add(card_sh.as_shape(actual_rect, egui::CornerRadius::same(card_r)));
                    }
                    let card_p = measure_p.with_clip_rect(actual_rect.expand(2.0));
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
                        egui::pos2(actual_rect.left() + 31.0, hdr_rect.center().y - hdr_g.size().y * 0.5),
                        hdr_g,
                        hdr_color,
                    );
                    let body_clip = Rect::from_min_max(
                        egui::pos2(actual_rect.left() + 8.0, hdr_rect.bottom() + 2.0),
                        egui::pos2(actual_rect.right() - 8.0, (actual_rect.bottom() - 4.0 - footer_h).max(hdr_rect.bottom())),
                    );
                    if body_clip.is_positive() {
                        measure_p.with_clip_rect(body_clip).galley(
                            egui::pos2(actual_rect.left() + 10.0, hdr_rect.bottom() + 6.0),
                            body_g,
                            body_color,
                        );
                    }
                }

                if card.ephemeral {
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
                measure_p.line_segment([anchor_pt, target_pt], Stroke::new(1.0_f32, border_col));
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
                        self.sel = (cr, cc);
                        self.sel_end = (cr, cc);
                        self.doc.view.extra_sel.clear();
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
}
