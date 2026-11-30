//! Canvas pictures and text boxes: object edits, drag gestures and undo.

use super::*;

impl SheetApp {
    /// 记录一次图片改动（插入/移动/缩放/删除）到撤销栈
    pub(crate) fn pic_commit(&mut self, label: &str, before: Vec<sheetcore::pic::Picture>) {
        self.pic_commit_layers(label,before,vec![]);
    }

    pub(crate) fn pic_commit_layers(&mut self,label:&str,before:Vec<sheetcore::pic::Picture>,chart_depths:Vec<(u64,usize,usize)>) {
        let after = self.wb.sheet(self.sheet_idx).pictures.clone();
        if before == after && chart_depths.is_empty() {
            return;
        }
        self.wb.sheet_mut(self.sheet_idx).pictures_dirty = true;
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: label.into(),
                merges: None,
                deltas: Vec::new(),
                focus: (self.sheet_idx, self.sel.0, self.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: Some(sheetcore::undo::PictureEdit {
                    sheet: self.sheet_idx,
                    before,
                    after, chart_depths,
                }),
                shapes: None,
                refresh_sizes: None,
            },
            false,
            sheetcore::tx::RecalcScope::None,
            false,
        );
    }

    /// 从文件读一张图，放进内存模型（不写盘；保存时才写回）
    pub(crate) fn insert_picture_file(&mut self, p: &std::path::Path) {
        if self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "插入图片")
            || self.block_unsynced_guest_edit("插入图片")
        {
            return;
        }
        let ext = p
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_else(|| "png".into());
        if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp") {
            self.status = format!("不支持的图片格式：{ext}");
            return;
        }
        match std::fs::read(p) {
            Ok(bytes) => {
                const MAX_IMAGE_DIM: u32 = 16_384;
                const MAX_IMAGE_PIXELS: u64 = 100_000_000;
                let dims = match image::ImageReader::new(std::io::Cursor::new(&bytes))
                    .with_guessed_format()
                    .ok()
                    .and_then(|r| r.into_dimensions().ok())
                {
                    Some(d) => d,
                    None => {
                        self.status = "这张图无法解码（文件可能损坏）".into();
                        return;
                    }
                };
                let (w, h) = dims;
                if w == 0
                    || h == 0
                    || w > MAX_IMAGE_DIM
                    || h > MAX_IMAGE_DIM
                    || u64::from(w).saturating_mul(u64::from(h)) > MAX_IMAGE_PIXELS
                {
                    self.status = format!("图片尺寸超出安全上限（{w}×{h}），已拒绝插入");
                    return;
                }
                let cols = ((w + 63) / 64).max(2);
                let rows = ((h + 19) / 20).max(2);
                let (r, c) = self.sel;
                let r2 = r.saturating_add(rows).min(1_048_575);
                let c2 = c.saturating_add(cols).min(16_383);
                let before = self.wb.sheet(self.sheet_idx).pictures.clone();
                let name = format!("图片 {}", before.len() + 1);
                self.wb.sheet_mut(self.sheet_idx).pictures.push(sheetcore::pic::Picture {
                    rect: (r, c, r2, c2),
                    off: [0; 4],
                    part: sheetcore::pic_write::memory_part(&bytes, &ext),
                    data: Some(std::sync::Arc::new(bytes)),
                    ext,
                    name,
                    ..Default::default()
                });
                self.pic_commit("插入图片", before);
                self.status = "已插入图片（保存后才写回文件，可撤销）".into();
            }
            Err(e) => self.status = format!("读图片失败：{e}"),
        }
    }

    /// Delete 命中选中的图片：删除并进撤销栈
    pub(crate) fn pic_delete(&mut self, i: usize) {
        if !self.object_edit_allowed("删除图片") {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
        }
        let depths = {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            sh.pictures.remove(i);
            let mut depths = Vec::new();
            for chart in &mut sh.charts {
                let old = chart.picture_depth;
                if old != usize::MAX && i < old {
                    chart.picture_depth -= 1;
                    depths.push((chart.uid.raw(), old, chart.picture_depth));
                }
            }
            sh.charts_dirty |= !depths.is_empty();
            depths
        };
        self.pic_sel = None;
        if self.pic_crop_dlg == Some(i) {
            self.pic_crop_dlg = None;
        }
        self.pic_commit_layers("删除图片", before, depths);
        self.status = "已删除图片（可撤销）".into();
    }

    /// 顺时针旋转选中图片 90°（可撤销，OOXML `<a:xfrm rot="..."/>` 持久化）
    pub(crate) fn pic_rotate_90(&mut self, i: usize) {
        if !self.object_edit_allowed("旋转图片")
        {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
        }
        let next_deg = {
            let pic = &mut self.wb.sheet_mut(self.sheet_idx).pictures[i];
            pic.rot_deg = (pic.rot_deg + 90.0).rem_euclid(360.0);
            pic.rot_deg
        };
        self.pic_commit("旋转图片", before);
        self.status = format!("已旋转图片至 {:.0}°（可撤销）", next_deg);
    }

    /// 调整图片叠放次序（置顶/置底，可撤销）
    pub(crate) fn pic_zorder(&mut self, i: usize, to_front: bool) {
        if !self.object_edit_allowed("调整图片层级")
        {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
        }
        let target = if to_front { before.len() - 1 } else { 0 };
        let count = before.len();
        let mut chart_depths = Vec::new();
        for chart in &mut self.wb.sheet_mut(self.sheet_idx).charts {
            let old = chart.picture_depth;
            let depth = old.min(count);
            let next = depth - usize::from(i < depth) + usize::from(!to_front);
            if next != depth { chart.picture_depth = next; chart_depths.push((chart.uid.raw(),old,next)); }
        }
        if i == target && chart_depths.is_empty() { return; }
        if !chart_depths.is_empty() { self.wb.sheet_mut(self.sheet_idx).charts_dirty = true; }
        {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            let pic = sh.pictures.remove(i);
            sh.pictures.insert(target, pic);
        }
        self.pic_sel = Some(target);
        if self.pic_crop_dlg == Some(i) {
            self.pic_crop_dlg = Some(target);
        }
        self.pic_commit_layers(if to_front { "图片置顶" } else { "图片置底" }, before,chart_depths);
        self.status = if to_front { "已将图片置于顶层" } else { "已将图片置于底层" }.into();
    }

    /// 复制一份图片副本并偏移 1 行 1 列（保留旋转与裁剪，可撤销）
    pub(crate) fn pic_duplicate(&mut self, i: usize) {
        if !self.object_edit_allowed("复制图片")
        {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        let Some(mut dup) = before.get(i).cloned() else { return };
        dup.rect = (
            dup.rect.0.saturating_add(1),
            dup.rect.1.saturating_add(1),
            dup.rect.2.saturating_add(1),
            dup.rect.3.saturating_add(1),
        );
        dup.name = format!("{} 副本", dup.name);
        let new_idx = {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            sh.pictures.push(dup);
            sh.pictures.len() - 1
        };
        self.pic_sel = Some(new_idx);
        self.pic_commit("复制图片", before);
        self.status = "已复制图片副本（可撤销）".into();
    }

    /// 设置图片四边裁剪比例 `[left, top, right, bottom]`（0.0..0.45，可撤销）
    pub(crate) fn pic_set_crop(&mut self, i: usize, mut crop: [f32; 4]) {
        if !self.object_edit_allowed("裁剪图片")
        {
            return;
        }
        for v in &mut crop {
            *v = v.clamp(0.0, 0.45);
        }
        if crop[0] + crop[2] > 0.9 {
            crop[2] = (0.9 - crop[0]).max(0.0);
        }
        if crop[1] + crop[3] > 0.9 {
            crop[3] = (0.9 - crop[1]).max(0.0);
        }
        let before = self.wb.sheet(self.sheet_idx).pictures.clone();
        if i >= before.len() {
            return;
        }
        self.wb.sheet_mut(self.sheet_idx).pictures[i].crop = crop;
        self.pic_commit("裁剪图片", before);
        self.status = "已更新图片裁剪比例（可撤销）".into();
    }

    /// 图片裁剪与旋转设置对话框
    pub(crate) fn pic_crop_dialog(&mut self, ctx: &egui::Context) {
        let Some(idx) = self.pic_crop_dlg else { return };
        let Some(pic_snapshot) = self.wb.sheet(self.sheet_idx).pictures.get(idx).cloned() else {
            self.pic_crop_dlg = None;
            return;
        };
        let mut crop = pic_snapshot.crop;
        let mut rot = pic_snapshot.rot_deg;
        let mut open = true;
        let mut apply = false;
        let mut reset = false;
        ui_kit::window(ctx, "图片裁剪与旋转", 340.0)
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                dlg_section(ui, "旋转角度");
                ui.horizontal(|ui| {
                    ui.add(egui::Slider::new(&mut rot, 0.0..=359.0).suffix("°").fixed_decimals(0));
                    if ui_kit::secondary_button(ui, "+90°").clicked() {
                        rot = (rot + 90.0).rem_euclid(360.0);
                    }
                });
                dlg_section(ui, "四边裁剪比例");
                let [ref mut cl, ref mut ct, ref mut cr, ref mut cb] = crop;
                for (label, val) in [
                    ("左裁剪", cl),
                    ("上裁剪", ct),
                    ("右裁剪", cr),
                    ("下裁剪", cb),
                ] {
                    let mut pct = *val * 100.0;
                    ui_kit::field(ui, label, |ui| {
                        if ui.add(egui::Slider::new(&mut pct, 0.0..=45.0).suffix("%").fixed_decimals(0)).changed() {
                            *val = pct / 100.0;
                        }
                    });
                }
                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, "还原").clicked() {
                        reset = true;
                    }
                    if ui_kit::primary_button(ui, "应用").clicked() {
                        apply = true;
                    }
                });
            });
        if reset {
            if self.object_edit_allowed("还原图片变换") {
                let before = self.wb.sheet(self.sheet_idx).pictures.clone();
                if let Some(p) = self.wb.sheet_mut(self.sheet_idx).pictures.get_mut(idx) {
                    p.crop = [0.0; 4];
                    p.rot_deg = 0.0;
                }
                self.pic_commit("还原图片变换", before);
                self.status = "已还原图片裁剪与旋转".into();
            }
        } else if apply {
            if self.object_edit_allowed("调整图片裁剪与旋转") {
                let before = self.wb.sheet(self.sheet_idx).pictures.clone();
                let next_rot = rot.rem_euclid(360.0);
                let next_crop = [
                    crop[0].clamp(0.0, 0.9),
                    crop[1].clamp(0.0, 0.9),
                    crop[2].clamp(0.0, 0.9),
                    crop[3].clamp(0.0, 0.9),
                ];
                let mut changed = false;
                if let Some(p) = self.wb.sheet_mut(self.sheet_idx).pictures.get_mut(idx) {
                    if (p.rot_deg - next_rot).abs() > 0.01 {
                        p.rot_deg = next_rot;
                        changed = true;
                    }
                    if p.crop != next_crop {
                        p.crop = next_crop;
                        changed = true;
                    }
                }
                if changed {
                    self.pic_commit("裁剪与旋转图片", before);
                    self.status = "已应用图片裁剪与旋转".into();
                }
            }
            open = false;
        }
        if !open {
            self.pic_crop_dlg = None;
        }
    }

    /// 本表文本框的屏幕矩形（相对表格原点；调用方自己加 gx(0)/gy(0)）
    pub(crate) fn tb_rect_px(&self, tb: &sheetcore::textbox::TextBox) -> (f32, f32, f32, f32) {
        let (cols, rows) = self.view_axes();
        tb.rect_px(&cols, &rows)
    }

    /// 新建文本框（像素矩形，相对表格原点）：写模型 + 记撤销 + 打开编辑框
    pub(crate) fn tb_create(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.tb_create_kind(x, y, w, h, sheetcore::textbox::ShapeKind::TextBox);
    }

    /// 新建指定几何类型的矢量形状或文本框（圆角矩形/箭头/直线/椭圆/菱形/标注框等，可撤销）
    pub(crate) fn tb_create_kind(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        kind: sheetcore::textbox::ShapeKind,
    ) {
        if self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "插入形状")
            || self.block_unsynced_guest_edit("插入形状")
        {
            return;
        }
        let (cols, rows) = self.view_axes();
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut tb = sheetcore::textbox::TextBox {
            kind,
            text: String::new(),
            fill: if kind == sheetcore::textbox::ShapeKind::Line {
                None
            } else {
                Some([0xDE, 0xEB, 0xF7])
            },
            line: Some([0x2F, 0x55, 0x97]),
            ..Default::default()
        };
        let max_id = before.iter().map(|t| t.id).max().unwrap_or(1);
        tb.id = max_id + 1;
        tb.name = format!("{} {}", kind.label(), before.len() + 1);
        tb.set_rect_px(&cols, &rows, x.max(0.0), y.max(0.0), w.max(60.0), h.max(24.0));
        let sh = self.wb.sheet_mut(self.sheet_idx);
        sh.textboxes.push(tb);
        sh.textboxes_dirty = true;
        let idx = sh.textboxes.len() - 1;
        let after = sh.textboxes.clone();
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: format!("插入{}", kind.label()),
                merges: None,
                deltas: Vec::new(),
                focus: (self.sheet_idx, self.sel.0, self.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: Some(sheetcore::undo::ShapeEdit {
                    sheet: self.sheet_idx,
                    before,
                    after,
                }),
                refresh_sizes: None,
            },
            false,
            sheetcore::tx::RecalcScope::None,
            false,
        );
        self.tb_sel = Some(idx);
        self.status = format!("已插入{}：可在对话框中编辑文字与样式", kind.label());
    }

    /// 选中的文本框进编辑对话框
    pub(crate) fn tb_open_edit(&mut self, idx: usize) {
        if let Some(tb) = self.wb.sheet(self.sheet_idx).textboxes.get(idx).cloned() {
            self.tb_dlg = Some((idx, tb));
        }
    }

    /// 对话框「确定」：整组前后进撤销栈
    pub(crate) fn tb_commit(&mut self, idx: usize, draft: sheetcore::textbox::TextBox) {
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        let mut changed = false;
        {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            if let Some(tb) = sh.textboxes.get_mut(idx) {
                if *tb != draft {
                    *tb = draft;
                    changed = true;
                }
                sh.textboxes_dirty |= changed;
            }
        }
        if !changed {
            return;
        }
        let after = self.wb.sheet(self.sheet_idx).textboxes.clone();
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: "修改文本框".into(),
                merges: None,
                deltas: Vec::new(),
                focus: (self.sheet_idx, self.sel.0, self.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: Some(sheetcore::undo::ShapeEdit {
                    sheet: self.sheet_idx,
                    before,
                    after,
                }),
                refresh_sizes: None,
            },
            false,
            sheetcore::tx::RecalcScope::None,
            false,
        );
        self.status = "文本框已更新".into();
    }

    /// 文本框拖动开始：手柄优先（缩放），其次点在框里（移动），绘制模式从起点画新框。
    /// 坐标是表格坐标（像素，相对表格原点）。
    pub(crate) fn tb_drag_begin(
        &mut self,
        pos: egui::Pos2,
        rects: &[(usize, (f32, f32, f32, f32))],
        tbs: &[sheetcore::textbox::TextBox],
    ) -> Option<TbDrag> {
        // 1) 已选中文本框的手柄
        if let Some(i) = self.tb_sel {
            if let Some((_, (x, y, w, h))) = rects.iter().find(|(k, _)| *k == i) {
                let r = Rect::from_min_size(egui::pos2(*x, *y), Vec2::new(*w, *h));
                if let Some(mode) = chart_handle_at(r, pos) {
                    return Some(TbDrag {
                        idx: i,
                        mode,
                        start: pos,
                        rect: (*x, *y, x + w, y + h),
                        before: tbs.to_vec(),
                    });
                }
            }
        }
        // 2) 绘制模式：mode 5 表示拖动右下角，起始矩形退化为点，首帧新建后固定 idx 避免每帧重复插入
        if self.tb_insert {
            return Some(TbDrag {
                idx: usize::MAX,
                mode: 5,
                start: pos,
                rect: (pos.x, pos.y, pos.x, pos.y),
                before: tbs.to_vec(),
            });
        }
        // 3) 点在框里：选中并整体移动
        for (i, (x, y, w, h)) in rects.iter().rev() {
            let r = Rect::from_min_size(egui::pos2(*x, *y), Vec2::new(*w, *h));
            if r.contains(pos) {
                self.tb_sel = Some(*i);
                return Some(TbDrag {
                    idx: *i,
                    mode: 0,
                    start: pos,
                    rect: (*x, *y, x + w, y + h),
                    before: tbs.to_vec(),
                });
            }
        }
        None
    }

    /// 拖动中：按手柄方向改矩形，写回模型（松手才进撤销栈）
    pub(crate) fn tb_drag_update(&mut self, d: &mut TbDrag, pos: egui::Pos2) {
        let dx = pos.x - d.start.x;
        let dy = pos.y - d.start.y;
        let (mut x0, mut y0, mut x1, mut y1) = if d.idx == usize::MAX || (self.tb_insert && d.mode == 5) {
            (
                d.start.x.min(pos.x),
                d.start.y.min(pos.y),
                d.start.x.max(pos.x),
                d.start.y.max(pos.y),
            )
        } else {
            let (mut x0, mut y0, mut x1, mut y1) = d.rect;
            match d.mode {
                0 => {
                    x0 += dx;
                    x1 += dx;
                    y0 += dy;
                    y1 += dy;
                }
                1 => {
                    x0 += dx;
                    y0 += dy;
                }
                2 => y0 += dy,
                3 => {
                    x1 += dx;
                    y0 += dy;
                }
                4 => x1 += dx,
                5 => {
                    x1 += dx;
                    y1 += dy;
                }
                6 => y1 += dy,
                7 => {
                    x0 += dx;
                    y1 += dy;
                }
                _ => x0 += dx,
            }
            (x0, y0, x1, y1)
        };
        if x1 - x0 < 24.0 || y1 - y0 < 16.0 {
            return;
        }
        let (cols, rows) = self.view_axes();
        let sh = self.wb.sheet_mut(self.sheet_idx);
        if d.idx == usize::MAX {
            let mut tb = sheetcore::textbox::TextBox {
                name: format!("文本框 {}", sh.textboxes.len() + 1),
                id: sh.textboxes.iter().map(|t| t.id).max().unwrap_or(1) + 1,
                ..Default::default()
            };
            tb.set_rect_px(&cols, &rows, x0, y0, x1 - x0, y1 - y0);
            sh.textboxes.push(tb);
            sh.textboxes_dirty = true;
            let new_idx = sh.textboxes.len() - 1;
            d.idx = new_idx;
            self.tb_sel = Some(new_idx);
        } else if let Some(tb) = sh.textboxes.get_mut(d.idx) {
            tb.set_rect_px(&cols, &rows, x0, y0, x1 - x0, y1 - y0);
            sh.textboxes_dirty = true;
        }
    }

    /// 松手：变化进撤销栈；绘制模式结束后直接打开编辑框
    pub(crate) fn tb_drag_end(&mut self, mut d: TbDrag) {
        if d.idx == usize::MAX {
            // 绘制模式：拖出来的就是最后一个
            if let Some(last) = self.wb.sheet(self.sheet_idx).textboxes.len().checked_sub(1) {
                d.idx = last;
                self.tb_sel = Some(last);
            }
        }
        let after = self.wb.sheet(self.sheet_idx).textboxes.clone();
        if after != d.before {
            let label = if d.mode == 0 { "移动文本框" } else { "调整文本框大小" };
            self.commit_cell_action_tx(
                sheetcore::undo::Action {
                    label: label.into(),
                    merges: None,
                    deltas: Vec::new(),
                    focus: (self.sheet_idx, self.sel.0, self.sel.1),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    pictures: None,
                    shapes: Some(sheetcore::undo::ShapeEdit {
                        sheet: self.sheet_idx,
                        before: d.before,
                        after,
                    }),
                    refresh_sizes: None,
                },
                false,
                sheetcore::tx::RecalcScope::None,
                false,
            );
            self.status = format!("{label}（保存后写回 Excel）");
        }
        if self.tb_insert {
            self.tb_insert = false;
            self.tb_open_edit(d.idx);
        }
    }

    /// 删除选中的文本框
    pub(crate) fn tb_delete(&mut self, idx: usize) {
        if self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "删除文本框") {
            return;
        }
        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
        if idx >= before.len() {
            return;
        }
        {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            sh.textboxes.remove(idx);
            sh.textboxes_dirty = true;
        }
        let after = self.wb.sheet(self.sheet_idx).textboxes.clone();
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: "删除文本框".into(),
                merges: None,
                deltas: Vec::new(),
                focus: (self.sheet_idx, self.sel.0, self.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: Some(sheetcore::undo::ShapeEdit {
                    sheet: self.sheet_idx,
                    before,
                    after,
                }),
                refresh_sizes: None,
            },
            false,
            sheetcore::tx::RecalcScope::None,
            false,
        );
        self.tb_sel = None;
        self.status = "已删除文本框".into();
    }

    /// 文本框对话框：文字 / 字号 / 粗斜体 / 颜色 / 填充 / 边框 / 对齐 / 换行
    pub(crate) fn tb_dialog(&mut self, ctx: &egui::Context) {
        let Some((idx, mut d)) = self.tb_dlg.clone() else {
            return;
        };
        let mut open = true;
        let mut ok = false;
        let mut del = false;
        ui_kit::window(ctx, "设置形状与文本框", 440.0)
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui_kit::field(ui, "形状", |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for k in sheetcore::textbox::ShapeKind::ALL {
                            if ui.selectable_label(d.kind == k, k.label()).clicked() {
                                d.kind = k;
                            }
                        }
                    });
                });
                ui_kit::field(ui, "文字", |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut d.text)
                            .desired_rows(3)
                            .desired_width(300.0)
                            .hint_text("可以分多行"),
                    );
                });
                ui.horizontal(|ui| {
                    ui_kit::field(ui, "字号", |ui| {
                        let mut v = d.size as f64;
                        if ui_kit::spin(ui, &mut v, 6.0, 72.0, 1.0, 64.0) {
                            d.size = v as f32;
                        }
                    });
                    ui.checkbox(&mut d.bold, "粗体");
                    ui.checkbox(&mut d.italic, "斜体");
                    ui.checkbox(&mut d.wrap, "自动换行");
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("对齐").size(12.0).weak());
                    for (v, name) in [(0u8, "左"), (1, "中"), (2, "右")] {
                        if ui.radio(d.align == v, name).clicked() {
                            d.align = v;
                        }
                    }
                });
                ui.add_space(2.0);
                let mut swatch_row = |ui: &mut egui::Ui, title: &str, cur: &mut Option<[u8; 3]>| {
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            egui::Vec2::new(64.0, 20.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(egui::RichText::new(title).size(12.0).weak());
                            },
                        );
                        if ui.radio(cur.is_none(), "无").clicked() {
                            *cur = None;
                        }
                        for c in [
                            [0x00, 0x00, 0x00],
                            [0xFF, 0xFF, 0xFF],
                            [0xFF, 0xF2, 0xCC],
                            [0xDE, 0xEB, 0xF7],
                            [0x00, 0xB0, 0x50],
                            [0xFF, 0x00, 0x00],
                        ] {
                            let (r, resp) = ui
                                .allocate_exact_size(egui::Vec2::splat(18.0), egui::Sense::click());
                            ui.painter().rect_filled(
                                r.shrink(1.0),
                                2.0,
                                egui::Color32::from_rgb(c[0], c[1], c[2]),
                            );
                            ui.painter().rect_stroke(
                                r,
                                2.0,
                                egui::Stroke::new(1.0, theme::palette().card_border),
                                egui::StrokeKind::Inside,
                            );
                            if *cur == Some(c) {
                                ui.painter().rect_stroke(
                                    r.expand(1.0),
                                    2.0,
                                    egui::Stroke::new(2.0, theme::palette().accent),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if resp.clicked() {
                                *cur = Some(c);
                            }
                        }
                    });
                };
                let mut fill = d.fill;
                swatch_row(ui, "填充", &mut fill);
                d.fill = fill;
                let mut line = d.line;
                swatch_row(ui, "边框", &mut line);
                d.line = line;
                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, "删除").clicked() {
                        del = true;
                    }
                    if ui_kit::secondary_button(ui, "取消").clicked() {
                        open = false;
                    }
                    if ui_kit::primary_button(ui, "确定").clicked() {
                        ok = true;
                    }
                });
            });
        if del {
            self.tb_delete(idx);
            self.tb_dlg = None;
            return;
        }
        if ok {
            self.tb_commit(idx, d);
            self.tb_dlg = None;
            return;
        }
        self.tb_dlg = if open { Some((idx, d)) } else { None };
    }
}
