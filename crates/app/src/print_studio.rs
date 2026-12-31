//! 出版级打印与预览工作室（超越 Excel / WPS）：
//! - 全矢量 GPU 实时预览（完整呈现 13 种边框、富文本、斜体/粗体/下划线/删除线/旋转、
//!   条件格式图标、迷你图、折线/柱形/饼图、真实高清图片与矢量水印）；
//! - 单页 / 双页对开对比视图 + 左侧页面缩略图导航 + 纸面直接拖拽页边距实时标尺；
//! - 原生 Windows GDI 硬件矢量打印（整本工作簿 / 当前表 / 选区 / 非连续页码 `"1,3-5,8"` + 系统打印机属性）；
//! - 零豆腐块多字体回退链 PDF（自动加载 Windows `.ttc` CJK 字体 + 整簿侧边栏 `/Outlines` 书签目录）；
//! - 150 / 300 DPI 高清 PNG 出版图导出 + 可视化左/中/右三区页眉页脚设计器 + 水印工作室。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::page::{PageSetup, PAPER_SIZES};
use sheetcore::print::{
    header_parts_with_ctx, page_ops_with, paginate_regions, parse_page_ranges,
    HeaderContext, Layout, Out, PdfFontPack,
};

use crate::doc_io::export_import::print_values_ready;
use crate::recalc_sched::{CalculationReadiness, calculation_readiness};
use crate::{native_print, ui_kit, SheetApp, FONT_SANS, FONT_SANS_BOLD};

/// 可视化三区页眉页脚设计器草稿
#[derive(Clone, Debug, Default)]
pub(crate) struct HfDraft {
    pub doc_uid: u64,
    pub wb_epoch: u64,
    pub sheet_id: u64,
    /// 0 = 常规，1 = 首页，2 = 偶数页
    pub tab: u8,
    /// 当前焦点区（0..=2 页眉左/中/右，3..=5 页脚左/中/右）
    pub active_zone: u8,
    pub different_first: bool,
    pub different_odd_even: bool,
    pub header: [String; 3],
    pub footer: [String; 3],
    pub first_header: [String; 3],
    pub first_footer: [String; 3],
    pub even_header: [String; 3],
    pub even_footer: [String; 3],
    // Snapshot just the editable fields. Avoid retaining page breaks or print areas.
    opened: [String; 6],
    opened_flags: (bool, bool),
    conflict: bool,
}

impl HfDraft {
    /// Overlay the user's edits on a preview or a private commit candidate.
    /// A conflicting preview remains editable but cannot be committed.
    fn overlay(&self, page: &mut PageSetup) -> bool {
        let mut compatible = true;
        let sections = [
            (&mut page.header, &self.header),
            (&mut page.footer, &self.footer),
            (&mut page.first_header, &self.first_header),
            (&mut page.first_footer, &self.first_footer),
            (&mut page.even_header, &self.even_header),
            (&mut page.even_footer, &self.even_footer),
        ];
        for ((current, draft), opened) in sections.into_iter().zip(&self.opened) {
            let original = split_hf_zones(opened);
            if draft == &original {
                continue;
            }
            let mut zones = split_hf_zones(current);
            let mut changed = false;
            for i in 0..3 {
                if draft[i] != original[i] && draft[i] != zones[i] {
                    compatible &= zones[i] == original[i];
                    zones[i].clone_from(&draft[i]);
                    changed = true;
                }
            }
            if changed {
                *current = compose_hf_zones(&zones);
            }
        }
        if self.different_first != self.opened_flags.0 {
            page.different_first_page = self.different_first;
        }
        if self.different_odd_even != self.opened_flags.1 {
            page.different_odd_even = self.different_odd_even;
        }
        compatible
    }

    #[inline]
    pub(crate) fn matches_key(&self, key: (u64, u64, u64)) -> bool {
        (self.doc_uid, self.wb_epoch, self.sheet_id) == key
    }
}

/// 打印工作室持久 UI 状态
/// 打印预览嵌入图片有界 LRU 纹理与已解码位图缓存：
/// - 容量 >= 128，逐条淘汰最久未使用项，彻底消除 49+ 张图文档 60 FPS 全清重解码抖动；
/// - 退出打印预览 / 切换工作簿标签 / 原位恢复 / 关闭标签时整表清空并释放 `TextureHandle` 显存。
pub(crate) const PREVIEW_TEXTURE_LRU_CAP: usize = 160;
/// 预览纹理单边像素上限，与网格图片缓存一致。
const PREVIEW_TEXTURE_MAX_SIDE: usize = 4096;

pub(crate) struct PreviewTextureCache {
    cap: usize,
    tick: u64,
    textures: HashMap<String, (u64, egui::TextureHandle)>,
    decoded: HashMap<String, (u64, std::sync::Arc<egui::ColorImage>)>,
    owner_doc: Option<(u64, u64)>,
}

impl Default for PreviewTextureCache {
    fn default() -> Self {
        Self::with_capacity(PREVIEW_TEXTURE_LRU_CAP)
    }
}

impl PreviewTextureCache {
    pub(crate) fn with_capacity(cap: usize) -> Self {
        Self {
            cap: cap.max(128),
            tick: 0,
            textures: HashMap::new(),
            decoded: HashMap::new(),
            owner_doc: None,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.textures.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.textures.is_empty() && self.decoded.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.textures.clear();
        self.textures.shrink_to_fit();
        self.decoded.clear();
        self.decoded.shrink_to_fit();
        self.owner_doc = None;
    }

    pub(crate) fn sync_doc(&mut self, doc_uid: u64, wb_epoch: u64) {
        if self.owner_doc != Some((doc_uid, wb_epoch)) {
            self.clear();
            self.owner_doc = Some((doc_uid, wb_epoch));
        }
    }

    pub(crate) fn forget_document(&mut self, doc_uid: u64) {
        if self.owner_doc.is_some_and(|(uid, _)| uid == doc_uid) {
            self.clear();
        }
    }

    pub(crate) fn get_or_load(
        &mut self,
        ctx: &egui::Context,
        key: &str,
        bytes: &[u8],
    ) -> Option<egui::TextureHandle> {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if let Some((last_used, handle)) = self.textures.get_mut(key) {
            *last_used = now;
            return Some(handle.clone());
        }
        let color_img = if let Some((last_used, cached)) = self.decoded.get_mut(key) {
            *last_used = now;
            std::sync::Arc::clone(cached)
        } else {
            // 超过显卡单边上限的纹理会让渲染后端直接 panic；长截图按比例缩小后再上传。
            let max_side = ctx.input(|i| i.max_texture_side).clamp(1, PREVIEW_TEXTURE_MAX_SIDE);
            let ci = std::sync::Arc::new(crate::image_cache::ImgCache::decode_color_image(
                bytes,
                max_side as u32,
            )?);
            if self.decoded.len() >= self.cap
                && let Some(victim) = self
                    .decoded
                    .iter()
                    .min_by_key(|(_, (t, _))| *t)
                    .map(|(k, _)| k.clone())
            {
                self.decoded.remove(&victim);
            }
            self.decoded.insert(key.to_owned(), (now, std::sync::Arc::clone(&ci)));
            ci
        };
        if self.textures.len() >= self.cap
            && let Some(victim) = self
                .textures
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
        {
            self.textures.remove(&victim);
        }
        let handle = ctx.load_texture(
            key.to_owned(),
            (*color_img).clone(),
            egui::TextureOptions::LINEAR,
        );
        self.textures.insert(key.to_owned(), (now, handle.clone()));
        Some(handle)
    }
}

/// 等驱动回答的最长时间，之后不带驱动设置打开对话框
const PRINTER_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// 系统打印对话框针对的表与设置，等待期间有变化就不再打开
#[derive(PartialEq)]
pub(crate) struct PrintTarget {
    doc_uid: u64,
    epoch: u64,
    generation: u64,
    preview: bool,
    scope: u8,
    regions: Vec<sheetcore::print::PrintRect>,
    pages: (u8, usize, u32, u32, String),
    sheet: u64,
    media: (u16, bool),
    options: native_print::NativePrintOptions,
}

pub(crate) struct DialogPrep {
    target: PrintTarget,
    sources: Vec<(u64, sheetcore::store::CellVersion, u64, PageSetup)>,
    started: std::time::Instant,
    rx: std::sync::mpsc::Receiver<Option<Vec<u8>>>,
}

pub(crate) struct PrintStudioState {
    pub printers_requested: bool,
    /// 打印范围作用域：0 = 当前工作表，1 = 整个工作簿（所有可见表），2 = 仅当前选区
    pub scope: u8,
    /// 智能自定义页码范围串（如 `"1, 3-5, 8"`；空串表示全部）
    pub page_range_text: String,
    /// 双面打印：0 = 打印机默认，1 = 单面，2 = 双面长边翻转，3 = 双面短边翻转
    pub duplex: u8,
    /// 逐份打印
    pub collate: bool,
    /// 双页对开视图
    pub facing_pages: bool,
    /// 左侧缩略图导航条
    pub show_thumbnails: bool,
    /// 用户调过滑杆或明确点选 100% 后，改变窗口大小也保留该预览倍率。
    manual_preview_zoom: bool,
    /// 纸面可拖拽页边距参考线
    pub show_margin_guides: bool,
    /// 高清 PNG 导出 DPI（150 或 300）
    pub png_dpi: u32,
    /// 水印配置面板展开开关
    pub watermark_open: bool,
    /// 系统原厂打印机属性对话框返回的 DEVMODEW 缓冲
    pub devmode_override: Option<native_print::DriverSettings>,
    /// 正在后台读取驱动设置、随后要打开的系统打印对话框
    pub dialog_prep: Option<Box<DialogPrep>>,
    /// 预览中嵌入图片的有界 LRU GPU 纹理缓存
    pub preview_textures: PreviewTextureCache,
    /// 可视化三区页眉页脚设计器草稿（堆上分配，按 `(doc_uid, wb_epoch, sheet_id)` 严格绑定）
    pub hf_draft: Option<Box<HfDraft>>,
    /// 纸面拖拽页边距期间的本地草稿 `((doc_uid, wb_epoch, sheet_id), [left, right, top, bottom])`（仅松手时提交一次 `set_page`）
    pub drag_margins: Option<((u64, u64, u64), [f32; 4])>,
    /// 水印滑杆/文本实时拖拽草稿 `((doc_uid, wb_epoch, sheet_id), WatermarkConfig)`（拖拽中画布即时预览，松手/失焦提交一次 `set_page`）
    pub watermark_draft: Option<((u64, u64, u64), sheetcore::page::WatermarkConfig)>,
    /// 高清长图 / 选区图 / 全部页批量导出工作台及后台任务状态（堆上分配，仅占 1 指针）
    pub image_export: Option<Box<crate::image_export::ImageExportState>>,
    #[cfg(test)]
    pub last_paper_rect: Option<Rect>,
    #[cfg(test)]
    pub last_wm_size_slider_rect: Option<(Rect, Rect)>,
    #[cfg(test)]
    pub last_wm_header_rect: Option<(Rect, Rect)>,
    #[cfg(test)]
    pub last_page_setup_btn_rect: Option<(Rect, Rect)>,

    #[cfg(test)]
    pub preview_test_print_calls: Option<usize>,
    /// 每次打印送出的各页文字，用于核对打印内容而不接触打印机。
    #[cfg(test)]
    pub test_printed: Option<Vec<Vec<String>>>,
}

impl Default for PrintStudioState {
    fn default() -> Self {
        Self {
            printers_requested: false,
            scope: 0,
            page_range_text: String::new(),
            duplex: 0,
            collate: true,
            facing_pages: false,
            show_thumbnails: true,
            manual_preview_zoom: false,
            show_margin_guides: true,
            png_dpi: 300,
            watermark_open: false,
            devmode_override: None,
            dialog_prep: None,
            preview_textures: PreviewTextureCache::default(),
            hf_draft: None,
            drag_margins: None,
            watermark_draft: None,
            image_export: None,
            #[cfg(test)]
            last_paper_rect: None,
            #[cfg(test)]
            last_wm_size_slider_rect: None,
            #[cfg(test)]
            last_wm_header_rect: None,
            #[cfg(test)]
            last_page_setup_btn_rect: None,

            #[cfg(test)]
            preview_test_print_calls: None,
            #[cfg(test)]
            test_printed: None,
        }
    }
}

/// 将 Excel 页眉/页脚字符串拆为 `(左区, 中区, 右区)`（无标记默认落入中区）
pub(crate) fn split_hf_zones(raw: &str) -> [String; 3] {
    let mut out = [String::new(), String::new(), String::new()];
    let mut zone = 1usize;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '&' {
            match chars.peek().copied() {
                Some('&') => {
                    chars.next();
                    out[zone].push_str("&&");
                    continue;
                }
                Some('L' | 'l') => {
                    chars.next();
                    zone = 0;
                    continue;
                }
                Some('C' | 'c') => {
                    chars.next();
                    zone = 1;
                    continue;
                }
                Some('R' | 'r') => {
                    chars.next();
                    zone = 2;
                    continue;
                }
                _ => {}
            }
        }
        out[zone].push(ch);
    }
    out
}

/// 将 `(左区, 中区, 右区)` 拼回标准 OOXML `&L...&C...&R...` 字符串
pub(crate) fn compose_hf_zones(zones: &[String; 3]) -> String {
    let l = zones[0].as_str();
    let c = zones[1].as_str();
    let r = zones[2].as_str();
    if l.is_empty() && c.is_empty() && r.is_empty() {
        return String::new();
    }
    let mut s = String::new();
    if !l.is_empty() {
        s.push_str("&L");
        s.push_str(l);
    }
    if !c.is_empty() {
        s.push_str("&C");
        s.push_str(c);
    }
    if !r.is_empty() {
        s.push_str("&R");
        s.push_str(r);
    }
    s
}

/// 进程级缓存 Windows 系统 CJK `.ttc`/`.ttf` 回退字体，用于 PDF 零豆腐块多字体回退链（`/F3` `/F4`）
fn cached_system_cjk_fallback() -> Option<(sheetcore::pdf::Font, Option<sheetcore::pdf::Font>)> {
    static FALLBACK: OnceLock<Option<(sheetcore::pdf::Font, Option<sheetcore::pdf::Font>)>> =
        OnceLock::new();
    FALLBACK
        .get_or_init(|| {
            let win = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
            let dir = PathBuf::from(win).join("Fonts");
            let reg_candidates = ["msyh.ttc", "simsun.ttc", "Deng.ttf", "simhei.ttf"];
            let bold_candidates = ["msyhbd.ttc", "Dengb.ttf"];
            let mut reg = None;
            for name in reg_candidates {
                let p = dir.join(name);
                if p.exists()
                    && let Ok(f) = sheetcore::pdf::Font::load(&p)
                {
                    reg = Some(f);
                    break;
                }
            }
            let reg = reg?;
            let mut bold = None;
            for name in bold_candidates {
                let p = dir.join(name);
                if p.exists()
                    && let Ok(f) = sheetcore::pdf::Font::load(&p)
                {
                    bold = Some(f);
                    break;
                }
            }
            Some((reg, bold))
        })
        .clone()
}

/// 界面用的 Segoe UI。内嵌字体与中文字库都没有泰铢、卢比、卢布等货币符号，导出时从这里补。
fn cached_symbol_font() -> Option<sheetcore::pdf::Font> {
    static SYMBOLS: OnceLock<Option<sheetcore::pdf::Font>> = OnceLock::new();
    SYMBOLS
        .get_or_init(|| {
            let win = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
            sheetcore::pdf::Font::load(&PathBuf::from(win).join(r"Fonts\segoeui.ttf")).ok()
        })
        .clone()
}

/// 组装完整的出版级 PDF 字体包：内嵌 `NotoSansSC Regular/Bold` + 自动系统 CJK `.ttc` 回退链
pub(crate) fn build_pdf_font_pack() -> anyhow::Result<PdfFontPack> {
    let regular = sheetcore::pdf::Font::parse_static(FONT_SANS)?;
    let bold = sheetcore::pdf::Font::parse_static(FONT_SANS_BOLD).ok();
    let (fallback, fallback_bold) = match cached_system_cjk_fallback() {
        Some((f, fb)) => (Some(f), fb),
        None => (None, None),
    };
    Ok(PdfFontPack {
        regular: regular.with_symbol_fallback(cached_symbol_font()),
        bold,
        fallback,
        fallback_bold,
    })
}

/// 构建当前工作簿与工作表的页眉页脚上下文（供页面布局视图和页眉设计器实时预览）
pub(crate) fn make_header_ctx(wb: &sheetcore::Workbook, sheet_idx: usize) -> HeaderContext {
    HeaderContext::for_workbook(wb, sheet_idx)
}

/// egui rounds glyph positions at each zoom. Fit the final mesh to the same
/// advance as the PDF without changing the font height or cached layout.
fn fit_preview_advance(galley: &mut std::sync::Arc<egui::Galley>, budget: f32) {
    let actual = galley.size().x;
    if budget <= 0.0 || actual <= budget {
        return;
    }
    let scale = budget / actual;
    let scale_rect = |rect: &mut Rect| {
        rect.min.x *= scale;
        rect.max.x *= scale;
    };
    let galley = std::sync::Arc::make_mut(galley);
    scale_rect(&mut galley.rect);
    scale_rect(&mut galley.mesh_bounds);
    for row in &mut galley.rows {
        scale_rect(&mut row.rect);
        scale_rect(&mut row.visuals.mesh_bounds);
        for glyph in &mut row.glyphs {
            glyph.pos.x *= scale;
            glyph.advance_width *= scale;
        }
        for vertex in &mut row.visuals.mesh.vertices {
            vertex.pos.x *= scale;
        }
    }
}

/// 将 `sheetcore::print::Out` 矢量显示列表完整绘制到 `egui::Painter` 纸张矩形上
/// （预览、缩略图、双页对开 100% 复用同一管线；拖拽水印草稿时可通过 `watermark_override` 零重算即时叠加）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_out_on_egui(
    ctx: &egui::Context,
    painter: &egui::Painter,
    page_rect: Rect,
    ph_pt: f32,
    ops: &Out,
    textures: &mut PreviewTextureCache,
    is_thumbnail: bool,
    watermark_override: Option<&[sheetcore::print::WatermarkOp]>,
) {
    let page_clip = page_rect.intersect(painter.clip_rect());
    if page_clip.width() <= 0.2 || page_clip.height() <= 0.2 {
        return;
    }
    let p = painter.with_clip_rect(page_clip);
    let s_pt = page_rect.height() / ph_pt.max(1.0);
    let to_xy = |x: f32, y: f32| -> Pos2 {
        egui::pos2(
            page_rect.min.x + x * s_pt,
            page_rect.min.y + (ph_pt - y) * s_pt,
        )
    };

    // 1. 实心矩形
    for &(x, y, w, h, rgb) in &ops.rects {
        let a = to_xy(x, y + h);
        let b = to_xy(x + w, y);
        p.rect_filled(
            Rect::from_min_max(a, b),
            0.0,
            Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
        );
    }

    // 2. 半透明矩形（数据条 / 透明填充）
    for &(x, y, w, h, rgb, alpha) in &ops.alpha_rects {
        let a = to_xy(x, y + h);
        let b = to_xy(x + w, y);
        let a8 = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        p.rect_filled(
            Rect::from_min_max(a, b),
            0.0,
            Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], a8),
        );
    }

    // 3. 填充多边形（饼图扇区、雷达面积、条件格式图标、批注红三角）
    for (pts, rgb) in &ops.polys {
        if pts.len() < 3 {
            continue;
        }
        let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
        let mut mesh = egui::Mesh::default();
        for &(px, py) in pts {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: to_xy(px, py),
                uv: egui::epaint::WHITE_UV,
                color: col,
            });
        }
        for i in 1..(pts.len() - 1) {
            mesh.indices.push(0);
            mesh.indices.push(i as u32);
            mesh.indices.push((i + 1) as u32);
        }
        p.add(egui::Shape::mesh(mesh));
    }

    let (base_text, labels) = ops.texts.split_at(ops.text_before_pictures.min(ops.texts.len()));
    let paint_labels = |items: &[sheetcore::print::TextOp]| {
        for t in items {
            if t.text.is_empty() {
                continue;
            }
            let px_size = (t.size * s_pt).max(if is_thumbnail { 1.5 } else { 3.0 });
            if is_thumbnail && px_size < 1.8 {
                continue;
            }
            let col = Color32::from_rgb(t.color[0], t.color[1], t.color[2]);
            let target_painter = match t.clip {
                Some([cx, cy, cw, ch]) => {
                    let cr = Rect::from_min_max(to_xy(cx, cy + ch), to_xy(cx + cw, cy)).intersect(page_clip);
                    if cr.width() <= 0.2 || cr.height() <= 0.2 {
                        continue;
                    }
                    p.with_clip_rect(cr)
                }
                None => p.with_clip_rect(page_clip),
            };
            let fam = if t.bold {
                crate::family_named("default-bold")
            } else {
                crate::family_named("default")
            };
            let mut job = egui::text::LayoutJob::default();
            job.append(
                &t.text,
                0.0,
                egui::TextFormat {
                    font_id: FontId::new(px_size, fam),
                    color: col,
                    italics: t.italic,
                    // Decorations are already emitted as clipped vector lines in `ops.lines`.
                    underline: Stroke::NONE,
                    strikethrough: Stroke::NONE,
                    ..Default::default()
                },
            );
            let mut galley = target_painter.layout_job(job);
            if let Some(width) = t.layout_width {
                fit_preview_advance(&mut galley, width * s_pt);
            }
            let base = to_xy(t.x, t.baseline);
            let top_left = egui::pos2(base.x, base.y - galley.size().y * 0.84);
            if t.rotation.abs() > 0.5 {
                let angle = -t.rotation.to_radians();
                target_painter.add(egui::Shape::Text(
                    egui::epaint::TextShape::new(top_left, galley, col).with_angle(angle),
                ));
            } else {
                target_painter.galley(top_left, galley, col);
            }
        }
    };
    paint_labels(base_text);
    // 4. 真实图片（按内容指纹有界 LRU 缓存 TextureHandle + 解码图像，完整还原裁剪比例、翻转与顺时针旋转角度）
    for (idx, (x, y, w, h, name, bytes, _ext)) in ops.images.iter().enumerate() {
        let sheetcore::print::PrintImageTransform {
            clip,
            crop,
            rot_deg,
            flip_h,
            flip_v,
        } = ops
            .image_transforms
            .get(idx)
            .copied()
            .unwrap_or_default();
        let p = match clip {
            Some([x, y, w, h]) => p.with_clip_rect(Rect::from_min_max(to_xy(x, y + h), to_xy(x + w, y))),
            None => p.clone(),
        };
        let key = format!("print_img:{name}:{}", bytes.len());
        let dest = Rect::from_min_max(to_xy(*x, *y + *h), to_xy(*x + *w, *y));
        if let Some(tex) = textures.get_or_load(ctx, &key, bytes) {
            let u0 = crop[0].clamp(0.0, 0.9);
            let v0 = crop[1].clamp(0.0, 0.9);
            let u1 = (1.0 - crop[2]).clamp((u0 + 0.02).min(1.0), 1.0);
            let v1 = (1.0 - crop[3]).clamp((v0 + 0.02).min(1.0), 1.0);
            let (ua, ub) = if flip_h { (u1, u0) } else { (u0, u1) };
            let (va, vb) = if flip_v { (v1, v0) } else { (v0, v1) };
            let rot = rot_deg.rem_euclid(360.0);
            let has_rot = rot > 0.01 && (360.0 - rot) > 0.01;
            if flip_h || flip_v || has_rot {
                let (sin_a, cos_a) = if has_rot {
                    rot.to_radians().sin_cos()
                } else {
                    (0.0, 1.0)
                };
                let c = dest.center();
                let rot_pt = |pt: Pos2| -> Pos2 {
                    if !has_rot {
                        return pt;
                    }
                    let dx = pt.x - c.x;
                    let dy = pt.y - c.y;
                    Pos2::new(c.x + dx * cos_a - dy * sin_a, c.y + dx * sin_a + dy * cos_a)
                };
                let mut mesh = egui::Mesh::with_texture(tex.id());
                mesh.vertices.push(egui::epaint::Vertex { pos: rot_pt(dest.left_top()), uv: Pos2::new(ua, va), color: Color32::WHITE });
                mesh.vertices.push(egui::epaint::Vertex { pos: rot_pt(dest.right_top()), uv: Pos2::new(ub, va), color: Color32::WHITE });
                mesh.vertices.push(egui::epaint::Vertex { pos: rot_pt(dest.right_bottom()), uv: Pos2::new(ub, vb), color: Color32::WHITE });
                mesh.vertices.push(egui::epaint::Vertex { pos: rot_pt(dest.left_bottom()), uv: Pos2::new(ua, vb), color: Color32::WHITE });
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
                p.add(egui::Shape::mesh(mesh));
            } else {
                let uv = Rect::from_min_max(Pos2::new(u0, v0), Pos2::new(u1, v1));
                p.image(tex.id(), dest, uv, Color32::WHITE);
            }
        } else {
            p.rect_stroke(
                dest,
                0.0,
                Stroke::new(0.8f32, Color32::from_gray(170)),
                egui::StrokeKind::Inside,
            );
        }
    }

    // 5. 实线（网格线、实线/双线边框、图表坐标轴）
    for &(x1, y1, x2, y2, lw, rgb) in &ops.lines {
        p.line_segment(
            [to_xy(x1, y1), to_xy(x2, y2)],
            Stroke::new(
                (lw * s_pt).max(0.35),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
            ),
        );
    }

    // 6. 虚线 / 点线 / 点划线（13 种 OOXML 边框 & 参考线）
    for sl in &ops.styled_lines {
        let p0 = to_xy(sl.x1, sl.y1);
        let p1 = to_xy(sl.x2, sl.y2);
        let stroke = Stroke::new(
            (sl.width * s_pt).max(0.4),
            Color32::from_rgb(sl.color[0], sl.color[1], sl.color[2]),
        );
        if sl.dash.is_empty() || is_thumbnail {
            p.line_segment([p0, p1], stroke);
        } else {
            let d0 = (sl.dash[0] * s_pt).max(1.2);
            let d1 = (sl.dash.get(1).copied().unwrap_or(sl.dash[0]) * s_pt).max(1.0);
            p.add(egui::Shape::dashed_line(&[p0, p1], stroke, d0, d1));
        }
    }

    // 7. 描边折线（折线图、散点连线、迷你图）
    for sp in &ops.stroke_polys {
        if sp.pts.len() < 2 {
            continue;
        }
        let pts: Vec<Pos2> = sp.pts.iter().map(|&(px, py)| to_xy(px, py)).collect();
        let stroke = Stroke::new(
            (sp.width * s_pt).max(0.5),
            Color32::from_rgb(sp.color[0], sp.color[1], sp.color[2]),
        );
        if sp.dash.is_empty() || is_thumbnail {
            p.add(egui::Shape::line(pts, stroke));
        } else {
            let d0 = (sp.dash[0] * s_pt).max(1.5);
            let d1 = (sp.dash.get(1).copied().unwrap_or(sp.dash[0]) * s_pt).max(1.2);
            p.add(egui::Shape::dashed_line(&pts, stroke, d0, d1));
        }
    }

    paint_labels(labels);

    // 9. 半透明斜角 / 平铺矢量水印（`(wm.x, wm.y)` 已是旋转后左基线原点，只需沿法线抬升字高基线）
    let watermarks = watermark_override.unwrap_or(&ops.watermarks);
    if !watermarks.is_empty() {
        for wm in watermarks {
            let px_size = (wm.size * s_pt).max(5.0);
            let a8 = (wm.opacity.clamp(0.02, 0.9) * 255.0).round() as u8;
            let col = Color32::from_rgba_unmultiplied(wm.color[0], wm.color[1], wm.color[2], a8);
            let galley = p.layout_no_wrap(
                wm.text.clone(),
                FontId::new(px_size, crate::family_named("default-bold")),
                col,
            );
            let angle = -wm.angle_deg.to_radians();
            let (sa, ca) = angle.sin_cos();
            let ascent = galley.size().y * 0.84;
            let base = to_xy(wm.x, wm.y);
            let pos = egui::pos2(base.x + ascent * sa, base.y - ascent * ca);
            p.add(egui::Shape::Text(
                egui::epaint::TextShape::new(pos, galley, col).with_angle(angle),
            ));
        }
    }
}

/// 工作室预览桌面语义底色（与页面布局视图 `page_view` 统一，消除旧式硬灰底）。
#[inline]
fn studio_desk_bg(pal: crate::theme::ThemePalette) -> Color32 {
    match pal.theme.resolve() {
        crate::theme::AppTheme::Light | crate::theme::AppTheme::System => {
            Color32::from_rgb(225, 230, 238)
        }
        crate::theme::AppTheme::EyeCare => Color32::from_rgb(206, 222, 208),
        crate::theme::AppTheme::Dark => Color32::from_rgb(15, 18, 24),
        crate::theme::AppTheme::HighContrast => Color32::BLACK,
    }
}

/// 预览主纸张弥散投影（高对比主题自动关闭为 `Shadow::NONE`）。
#[inline]
fn preview_paper_shadow(pal: crate::theme::ThemePalette) -> egui::epaint::Shadow {
    ui_kit::card_shadow(pal, 14, 4)
}

/// 左侧缩略图纸张柔和弥散投影（高对比主题自动关闭为 `Shadow::NONE`）。
#[inline]
fn thumbnail_paper_shadow(pal: crate::theme::ThemePalette) -> egui::epaint::Shadow {
    ui_kit::card_shadow(pal, 6, 2)
}

/// 在预览台上绘制单张真实纸张：弥散投影（绘于外层 `outer_painter` 避免被纸面裁剪）+ 纯白纸面 + 矢量内容 + 细腻纸边。
#[allow(clippy::too_many_arguments)]
fn paint_preview_paper_sheet(
    ctx: &egui::Context,
    outer_painter: &egui::Painter,
    paper_painter: &egui::Painter,
    pr: Rect,
    ph: f32,
    ops: &Out,
    textures: &mut PreviewTextureCache,
    pal: crate::theme::ThemePalette,
    watermark_override: Option<&[sheetcore::print::WatermarkOp]>,
) {
    let shadow = preview_paper_shadow(pal);
    if shadow != egui::epaint::Shadow::NONE {
        outer_painter.add(shadow.as_shape(pr, egui::CornerRadius::same(2)));
    }
    paper_painter.rect_filled(pr, 2.0, Color32::WHITE);
    paint_out_on_egui(
        ctx,
        paper_painter,
        pr,
        ph,
        ops,
        textures,
        false,
        watermark_override,
    );
    let border = if pal.theme.resolve() == crate::theme::AppTheme::HighContrast {
        pal.card_border
    } else {
        Color32::from_rgb(203, 211, 223)
    };
    paper_painter.rect_stroke(
        pr,
        2.0,
        Stroke::new(1.0f32, border),
        egui::StrokeKind::Inside,
    );
}

/// 在纸张矩形内绘制 4 条虚线页边距参考线（左 / 右 / 上 / 下，含可选页眉/页脚参考线，严格裁剪在纸面以内）
fn paint_margin_guide_lines(
    painter: &egui::Painter,
    pr: Rect,
    ph_pt: f32,
    margins: [f32; 6],
    show_hf_guides: (bool, bool),
) {
    let clip = pr.intersect(painter.clip_rect());
    if clip.width() <= 0.5 || clip.height() <= 0.5 {
        return;
    }
    let gp = painter.with_clip_rect(clip);
    let s_pt = pr.height() / ph_pt.max(1.0);
    let lx = pr.min.x + margins[0] * 72.0 * s_pt;
    let rx = pr.max.x - margins[1] * 72.0 * s_pt;
    let ty = pr.min.y + margins[2] * 72.0 * s_pt;
    let by = pr.max.y - margins[3] * 72.0 * s_pt;
    let pal = crate::theme::palette();
    let (guide_col, guide_w) = if pal.theme == crate::theme::AppTheme::HighContrast {
        (Color32::from_rgb(0, 56, 168), 1.5_f32)
    } else {
        let light_acc =
            crate::theme::palette_for_accent(crate::theme::AppTheme::Light, pal.accent_preset)
                .accent;
        (
            Color32::from_rgba_unmultiplied(light_acc.r(), light_acc.g(), light_acc.b(), 190),
            1.0_f32,
        )
    };
    let guide_stroke = Stroke::new(guide_w, guide_col);
    gp.add(egui::Shape::dashed_line(
        &[Pos2::new(lx, pr.min.y), Pos2::new(lx, pr.max.y)],
        guide_stroke,
        4.0,
        3.0,
    ));
    gp.add(egui::Shape::dashed_line(
        &[Pos2::new(rx, pr.min.y), Pos2::new(rx, pr.max.y)],
        guide_stroke,
        4.0,
        3.0,
    ));
    gp.add(egui::Shape::dashed_line(
        &[Pos2::new(pr.min.x, ty), Pos2::new(pr.max.x, ty)],
        guide_stroke,
        4.0,
        3.0,
    ));
    gp.add(egui::Shape::dashed_line(
        &[Pos2::new(pr.min.x, by), Pos2::new(pr.max.x, by)],
        guide_stroke,
        4.0,
        3.0,
    ));
    let hf_col = Color32::from_rgba_unmultiplied(guide_col.r(), guide_col.g(), guide_col.b(), 110);
    let hf_stroke = Stroke::new(0.8_f32, hf_col);
    if show_hf_guides.0 {
        let hy = pr.min.y + margins[4] * 72.0 * s_pt;
        gp.add(egui::Shape::dashed_line(
            &[Pos2::new(pr.min.x, hy), Pos2::new(pr.max.x, hy)],
            hf_stroke,
            2.0,
            3.0,
        ));
    }
    if show_hf_guides.1 {
        let fy = pr.max.y - margins[5] * 72.0 * s_pt;
        gp.add(egui::Shape::dashed_line(
            &[Pos2::new(pr.min.x, fy), Pos2::new(pr.max.x, fy)],
            hf_stroke,
            2.0,
            3.0,
        ));
    }
}

/// 组装某一作用域（当前表 / 整本工作簿 / 仅选区）的有效 `PageSetup` 列表
fn effective_setup_for_scope(
    sheet: &sheetcore::Sheet,
    base_setup: &PageSetup,
    scope: u8,
    sel_rect: (u32, u32, u32, u32),
) -> PageSetup {
    let mut s = base_setup.clone();
    if scope == 2 {
        s.replace_print_area(Some(sel_rect));
    }
    let _ = sheet;
    s
}

/// 生成预览页面索引列表（整合 `print_range` + 智能自定义串 `"1,3-5,8"`）
fn selected_page_indices(
    print_range: u8,
    preview_page: usize,
    print_from: u32,
    print_to: u32,
    range_text: &str,
    total: usize,
) -> Vec<usize> {
    let total = total.max(1);
    match print_range {
        1 => vec![preview_page.min(total - 1)],
        2 => {
            if !range_text.trim().is_empty() {
                parse_page_ranges(range_text, total)
            } else {
                let lo = print_from.min(print_to) as usize;
                let hi = print_from.max(print_to) as usize;
                if hi < 1 || lo > total {
                    Vec::new()
                } else {
                    let a = lo.max(1) - 1;
                    let b = hi.min(total) - 1;
                    (a..=b).collect()
                }
            }
        }
        _ => (0..total).collect(),
    }
}

struct SheetPrintPlan {
    sheet_idx: usize,
    layout: Layout,
    spec: native_print::PrintPageSpec,
    page_indices: Vec<usize>,
    include_comment_summary: bool,
}

struct NativePrintPlan {
    media_specs: Vec<native_print::PrintPageSpec>,
    sheets: Vec<SheetPrintPlan>,
}

/// 按需逐页流式生成原生打印载荷的迭代器：
/// - 每张工作表仅在进入时构建一份 `SheetPageRenderer`（共享 `CfStats`/`MergeIndex`/`Calc`），离开该表立即释放；
/// - 每次 `next()` 仅生成并交出当前 1 页 `Out`，GDI 绘制完成后立即 `drop`，禁止在内存中堆积整份作业的 `Vec<Out>`。
struct NativePrintPageStream<'a> {
    wb: &'a sheetcore::Workbook,
    plans: Vec<SheetPrintPlan>,
    plan_idx: usize,
    page_cursor: usize,
    renderer: Option<sheetcore::print::SheetPageRenderer<'a>>,
    pending_comments: std::ops::Range<usize>,
}

impl<'a> NativePrintPageStream<'a> {
    fn new(wb: &'a sheetcore::Workbook, plans: Vec<SheetPrintPlan>) -> Self {
        Self {
            wb,
            plans,
            plan_idx: 0,
            page_cursor: 0,
            renderer: None,
            pending_comments: 0..0,
        }
    }
}

impl<'a> Iterator for NativePrintPageStream<'a> {
    type Item = anyhow::Result<native_print::StreamingPage<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let plan = self.plans.get(self.plan_idx)?;
            let next = if let Some(&pi) = plan.page_indices.get(self.page_cursor) {
                self.page_cursor += 1;
                if self.page_cursor == plan.page_indices.len() && plan.include_comment_summary {
                    self.pending_comments = plan.layout.pages.len()..plan.layout.total_pages();
                }
                Some(pi)
            } else {
                self.pending_comments.next()
            };
            if let Some(pi) = next {
                let sheet_idx = plan.sheet_idx;
                let renderer = self
                    .renderer
                    .get_or_insert_with(|| sheetcore::print::SheetPageRenderer::new(self.wb, sheet_idx));
                let out = renderer.page_ops(&plan.layout, pi, self.wb.path.as_deref());
                return Some(Ok(native_print::StreamingPage {
                    spec: plan.spec,
                    out: native_print::PageOut::Owned(out),
                }));
            }
            self.renderer = None;
            self.plan_idx += 1;
            self.page_cursor = 0;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_native_print_plan(
    wb: &sheetcore::Workbook,
    active_sheet: usize,
    scope: u8,
    regions: &[sheetcore::print::PrintRect],
    print_range: u8,
    preview_page: usize,
    print_from: u32,
    print_to: u32,
    range_text: &str,
    en: bool,
) -> Result<NativePrintPlan, String> {
    let sheet_indices: Vec<usize> = if scope == 1 {
        wb.sheets
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.hidden)
            .map(|(i, _)| i)
            .collect()
    } else {
        vec![active_sheet]
    };

    let mut media_specs = Vec::new();
    let mut sheets = Vec::with_capacity(sheet_indices.len());
    for idx in sheet_indices {
        let sh = &wb.sheets[idx];
        let eff_base = sheetcore::print::effective_page_setup(wb, idx);
        if scope == 2 && regions.is_empty() {
            return Err(if en {
                "Select a print area"
            } else {
                "请先选择打印区域"
            }
            .into());
        }
        let layout = paginate_regions(sh, &eff_base, if scope == 2 { regions } else { &[] });
        let setup = layout.setup();
        let (pw, ph) = layout.page_size;
        let page_list = if scope == 1 || print_range == 0 {
            (0..layout.pages.len()).collect::<Vec<_>>()
        } else {
            selected_page_indices(
                print_range,
                preview_page,
                print_from,
                print_to,
                range_text,
                layout.total_pages(),
            )
        };
        if scope != 1 && print_range == 2 && page_list.is_empty() {
            let total_pages = layout.total_pages().max(1);
            return Err(if en {
                let unit = if total_pages == 1 { "page" } else { "pages" };
                format!(
                    "Invalid custom page range or out of bounds ({total_pages} {unit} total)"
                )
            } else {
                format!("自定义页码范围无效或超出总页数（共 {total_pages} 页）")
            });
        }
        let include_comment_summary = scope == 1 || print_range == 0;
        if page_list.is_empty() {
            continue;
        }
        let spec = native_print::PrintPageSpec {
            width_pt: pw,
            height_pt: ph,
            paper_code: setup.paper,
            landscape: setup.landscape,
            black_and_white: setup.black_and_white,
        };
        media_specs.push(spec);
        sheets.push(SheetPrintPlan {
            sheet_idx: idx,
            layout,
            spec,
            page_indices: page_list,
            include_comment_summary,
        });
    }

    if media_specs.is_empty() {
        return Err(if en {
            "Nothing to print in the selected range"
        } else {
            "当前范围没有可打印内容"
        }
        .into());
    }
    Ok(NativePrintPlan {
        media_specs,
        sheets,
    })
}

/// 计算工作表浮动对象与辅助集合的轻量指纹（纳入图表 `anchor`、图片 `rect`/`off`、
/// 文本框 `(from, to)` 锚点坐标及批注/迷你图/条件格式/行列样式计数），供页面设置分页缓存与打印预览缓存共用。
#[inline]
pub(crate) fn sheet_print_objects_fingerprint(sheet: &sheetcore::Sheet) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    sheet.pictures.len().hash(&mut h);
    for pic in &sheet.pictures {
        pic.rect.hash(&mut h);
        pic.off.hash(&mut h);
    }
    sheet.charts.len().hash(&mut h);
    for ch in &sheet.charts {
        ch.anchor.hash(&mut h);
    }
    sheet.textboxes.len().hash(&mut h);
    for tb in &sheet.textboxes {
        tb.from.hash(&mut h);
        tb.to.hash(&mut h);
    }
    sheet.notes.revision().hash(&mut h);
    sheet.threads.revision().hash(&mut h);
    for d in &sheet.display_shapes {
        d.from.hash(&mut h);
        d.to.hash(&mut h);
    }
    sheet.sparklines.len().hash(&mut h);
    sheet.cf.blocks.len().hash(&mut h);
    sheet.rich.len().hash(&mut h);
    sheet.row_styles.len().hash(&mut h);
    sheet.col_styles.len().hash(&mut h);
    h.finish()
}

/// 保证预览工具条有足够宽度容纳翻页与缩放，短屏也能操作两栏各自的滚动区。
/// 只有屏幕或用户调整后的窗口放不下两栏时才让整个工作区滚动，关闭按钮留在外面。
fn studio_panels(
    ui: &mut egui::Ui,
    left_w: f32,
    add: impl FnOnce(&mut egui::Ui, f32, f32),
) {
    let min_w = left_w + 372.0; // 分隔线及间距 + 双行工具条
    let available_h = ui_kit::body_height_above_footer(ui);
    let body_h = (available_h - 10.0).max(224.0);
    let draw = |ui: &mut egui::Ui| {
        ui.set_min_size(Vec2::new(min_w, body_h));
        let top = ui.cursor().top();
        ui.horizontal_top(|ui| add(ui, top, body_h));
    };
    if ui.available_width() < min_w || available_h < body_h {
        ui_kit::body_above_footer(ui, draw);
    } else {
        draw(ui);
    }
}

impl PrintStudioState {
    /// 在预览台完成布局后绘制工具条的缩放区，自动适应只影响本帧的纸张显示。
    fn preview_zoom_controls(
        &mut self,
        ui: &mut egui::Ui,
        requested: &mut f32,
        desk: Vec2,
        paper: Vec2,
        facing: bool,
    ) -> f32 {
        let tr = crate::i18n::pick;
        let mut zoom = if self.manual_preview_zoom || *requested != 1.0 {
            requested.clamp(0.1, 2.2)
        } else {
            // 留出两侧阴影和像素取整余量，双页间距与下方画布一致。
            let available = desk - Vec2::splat(24.0);
            let page_w = if facing { (available.x - 16.0) * 0.5 } else { available.x };
            let fit = (page_w / paper.x).min(available.y / paper.y);
            ((fit * 100.0).floor() / 100.0).clamp(0.1, 1.0)
        };
        let reset = ui_kit::pill(
            ui,
            &format!("{:.0}%", zoom * 100.0),
            tr("重置预览缩放为 100%", "Reset preview zoom to 100%"),
        )
        .clicked();
        if reset {
            zoom = 1.0;
        }
        if ui_kit::vector_zoom_slider(
            ui,
            "print_preview_zoom",
            &mut zoom,
            96.0,
            tr("打印预览缩放", "Print preview zoom"),
        ) || reset {
            zoom = zoom.clamp(0.1, 2.2);
            *requested = zoom;
            self.manual_preview_zoom = true;
        }
        zoom
    }

    pub(crate) fn clear_sheet_drafts(&mut self) {
        self.drag_margins = None;
        self.watermark_draft = None;
        self.hf_draft = None;
    }

    #[inline]
    pub(crate) fn has_open_image_export_dialog(&self) -> bool {
        self.image_export
            .as_ref()
            .is_some_and(|st| st.has_open_dialog())
    }

    /// 切换文档 / 原位恢复 / 关闭活动标签时统一释放预览 GPU 纹理与全部未提交草稿，
    /// 并将当前图片导出弹窗中仍在运行的任务平滑托管至后台队列（按 `doc_uid` 隔离）。
    pub(crate) fn on_doc_switch_reset(&mut self) {
        self.clear_sheet_drafts();
        self.preview_textures.clear();
        if let Some(st) = self.image_export.as_mut() {
            st.on_doc_switch_reset();
        }
    }

    /// 关闭标签页时精准释放归属于 `doc_uid` 的预览 GPU 纹理、草稿与后台图片导出任务，不误伤其他活动文档。
    pub(crate) fn forget_document(&mut self, doc_uid: u64) {
        self.preview_textures.forget_document(doc_uid);
        if let Some(st) = self.image_export.as_mut() {
            st.forget_document(doc_uid);
        }
        if self.drag_margins.is_some_and(|((uid, _, _), _)| uid == doc_uid) {
            self.drag_margins = None;
        }
        if self
            .watermark_draft
            .as_ref()
            .is_some_and(|((uid, _, _), _)| *uid == doc_uid)
        {
            self.watermark_draft = None;
        }
        if self
            .hf_draft
            .as_ref()
            .is_some_and(|draft| draft.doc_uid == doc_uid)
        {
            self.hf_draft = None;
        }
    }
}

impl SheetApp {
    #[inline]
    fn print_studio_draft_key(&self) -> (u64, u64, u64) {
        let sheet_id = self.wb.sheets.get(self.sheet_idx).map_or(0, |s| s.identity);
        (self.doc_uid, self.workspace.wb_epoch, sheet_id)
    }

    /// 计算打印工作室当前作用域下的 `(base_setup, effective_setup)`，
    /// 供实时预览与后台单页 PNG 导出共享完全一致的缓存键。
    fn current_studio_effective_setup(&self) -> (PageSetup, PageSetup) {
        let draft_key = self.print_studio_draft_key();
        let sheet = self.wb.sheet(self.sheet_idx);
        let mut base_setup = if self.dialogs.page_setup.page_setup_open
            && self.dialogs.page_setup.page_setup_sheet == sheet.identity
        {
            self.dialogs.page_setup.page_setup_draft.clone()
        } else {
            sheet.page.clone()
        };
        if self.dialogs.page_setup.hf_dlg
            && let Some(hf) = self.print_studio.hf_draft.as_ref()
            && hf.matches_key(draft_key)
        {
            hf.overlay(&mut base_setup);
        }
        let mut eff_setup = effective_setup_for_scope(
            sheet,
            &base_setup,
            self.print_studio.scope,
            self.sel_rect(),
        );
        if eff_setup.title_rows.is_none() {
            eff_setup.title_rows =
                sheetcore::print::effective_page_setup(&self.wb, self.sheet_idx).title_rows;
        }
        (base_setup, eff_setup)
    }

    fn print_regions(&self) -> Vec<sheetcore::print::PrintRect> {
        if self.print_studio.scope == 2 {
            let mut regions = self.sel_rects();
            // The active area comes first, followed by the additional ranges in order.
            regions.rotate_right(1);
            // Repeat selections do not print duplicate pages. Keep first occurrence.
            let mut seen = std::collections::HashSet::new();
            regions.retain(|r| seen.insert(*r));
            regions
        } else {
            Vec::new()
        }
    }

    fn preview_cache_key(&self, setup: &PageSetup) -> crate::grid_render_cache::PrintPreviewCacheKey {
        let sheet = self.wb.sheet(self.sheet_idx);
        let extra_fp = sheet_print_objects_fingerprint(sheet)
            .wrapping_add(self.doc_gen.wrapping_mul(31));
        (
            self.doc_uid,
            sheet.identity,
            sheet.cell_version().clone(),
            sheet.display_style_revision(),
            sheet.rows.revision(),
            sheet.cols.revision(),
            sheet.hidden_rows.revision(),
            sheet.hidden_rows_user.revision(),
            sheet.hidden_cols.revision(),
            sheet.merges_revision() ^ extra_fp,
            (setup.clone(), self.print_regions()),
            self.wb.path.clone(),
        )
    }

    /// 获取当前预览页（复用 `SheetRenderCache` 与 LRU 单页缓存，含对象/批注/迷你图版本防脏）
    fn cached_preview_layout_and_ops(
        &mut self,
        setup: &PageSetup,
        req_page: usize,
    ) -> (std::sync::Arc<Layout>, std::sync::Arc<Out>, usize) {
        let cache_key = self.preview_cache_key(setup);
        let hit = self
            .caches
            .normal_page_breaks
            .print_preview
            .as_ref()
            .is_some_and(|c| c.key == cache_key);
        if !hit {
            let built = std::sync::Arc::new(sheetcore::print::paginate_preview_regions(
                self.wb.sheet(self.sheet_idx),
                setup,
                &cache_key.10.1,
            ));
            let renderer = sheetcore::print::SheetRenderCache::new(&self.wb, self.sheet_idx);
            #[cfg(test)]
            {
                self.caches.normal_page_breaks.print_preview_renderer_builds += 1;
            }
            self.caches.normal_page_breaks.print_preview =
                Some(Box::new(crate::grid_render_cache::PrintPreviewCache {
                    key: cache_key,
                    layout: built,
                    renderer,
                    page_ops: std::collections::HashMap::new(),
                    access_clock: 0,
                }));
        }
        let layout = self
            .caches
            .normal_page_breaks
            .print_preview
            .as_ref()
            .unwrap()
            .layout
            .clone();
        let total = layout.total_pages().max(1);
        let page_no = req_page.min(total - 1);
        let ops = self.cached_preview_page_ops(&layout, page_no);
        (layout, ops, total)
    }

    fn cached_preview_page_ops(
        &mut self,
        layout: &Layout,
        page_no: usize,
    ) -> std::sync::Arc<Out> {
        let wb = &self.wb;
        let si = self.sheet_idx;
        if let Some(cache) = self.caches.normal_page_breaks.print_preview.as_mut() {
            if let Some((tick, ops)) = cache.page_ops.get_mut(&page_no) {
                cache.access_clock = cache.access_clock.wrapping_add(1);
                *tick = cache.access_clock;
                return ops.clone();
            }
            let built = std::sync::Arc::new(cache.renderer.page_ops(
                wb,
                si,
                layout,
                page_no,
                wb.path.as_deref(),
            ));
            if cache.page_ops.len() >= crate::grid_render_cache::PRINT_PREVIEW_PAGE_OPS_CAP
                && let Some((&oldest_page, _)) = cache.page_ops.iter().min_by_key(|(_, (t, _))| *t)
            {
                cache.page_ops.remove(&oldest_page);
            }
            cache.access_clock = cache.access_clock.wrapping_add(1);
            cache
                .page_ops
                .insert(page_no, (cache.access_clock, built.clone()));
            return built;
        }
        std::sync::Arc::new(page_ops_with(
            wb,
            si,
            layout,
            page_no,
            wb.path.as_deref(),
        ))
    }

    fn printer_options(&self, scope: u8) -> native_print::NativePrintOptions {
        native_print::NativePrintOptions {
            printer: self.dialogs.page_setup.page_setup_printer.clone(),
            copies: self.dialogs.page_setup.print_copies.clamp(1, 999) as u16,
            duplex: self.print_studio.duplex,
            collate: self.print_studio.collate,
            // 整本作业由各表的页面渲染器分别处理黑白，保留彩色工作表。
            color: scope == 1 || !self.wb.sheet(self.sheet_idx).page.black_and_white,
            devmode_override: self.print_studio.devmode_override.as_ref()
                .filter(|d| d.printer == self.dialogs.page_setup.page_setup_printer).cloned(),
        }
    }

    /// 驱动可能在等一台没有响应的打印机，先在后台取得它的设置，再由 [`Self::poll_system_print`] 打开对话框。
    fn system_print(&mut self) {
        #[cfg(test)]
        assert!(self.print_studio.preview_test_print_calls.is_none(), "unexpected system print");
        self.prepare_system_print(native_print::prepare_print_dialog);
    }

    fn prepare_system_print(
        &mut self,
        prepare: impl FnOnce(&native_print::NativePrintOptions, (u16, bool)) -> Option<Vec<u8>> + Send + 'static,
    ) {
        if self.print_studio.dialog_prep.is_some() || !print_values_ready(self) {
            return;
        }
        let target = self.system_print_target();
        let (options, media) = (target.options.clone(), target.media);
        let (tx, rx) = std::sync::mpsc::channel();
        let sources = self.system_print_sources()
            .map(|s| (s.identity, s.cell_version().clone(), s.display_style_revision(), s.page.clone()))
            .collect();
        self.print_studio.dialog_prep =
            Some(Box::new(DialogPrep { target, sources, started: std::time::Instant::now(), rx }));
        self.status = crate::i18n::pick("正在读取打印机设置…", "Reading the printer settings…").into();
        crate::bg_gate::spawn_named("cellan-print-settings", move || {
            let _ = tx.send(prepare(&options, media));
        });
    }

    fn system_print_sources(&self) -> impl Iterator<Item = &sheetcore::Sheet> {
        let all = self.print_studio.scope == 1;
        let sheets = if all {
            self.wb.sheets.as_slice()
        } else {
            std::slice::from_ref(self.wb.sheet(self.sheet_idx))
        };
        sheets.iter().filter(move |sheet| !all || !sheet.hidden)
    }

    fn system_print_target(&self) -> PrintTarget {
        let sheet = self.wb.sheet(self.sheet_idx);
        PrintTarget {
            doc_uid: self.doc_uid,
            epoch: self.workspace.wb_epoch,
            generation: self.doc_gen,
            preview: self.dialogs.page_setup.print_preview,
            scope: self.print_studio.scope,
            regions: self.print_regions(),
            pages: (
                self.dialogs.page_setup.print_range, self.dialogs.page_setup.preview_page,
                self.dialogs.page_setup.print_from, self.dialogs.page_setup.print_to,
                self.print_studio.page_range_text.clone(),
            ),
            sheet: sheet.identity,
            media: (sheet.page.paper, sheet.page.landscape),
            options: self.printer_options(self.print_studio.scope),
        }
    }

    /// 后台取得驱动设置后，在界面线程打开系统打印对话框。
    pub(crate) fn poll_system_print(&mut self) {
        if let Some((options, settings)) = self.take_prepared_system_print()
            && print_values_ready(self)
        {
            // 窗口失去焦点时对话框没有归属窗口，留到用户回来再打开。
            self.open_system_print(options, settings.as_deref());
        }
        if self.print_studio.dialog_prep.is_some()
            && let Some(ctx) = &self.caches.ui_ctx
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn take_prepared_system_print(
        &mut self,
    ) -> Option<(native_print::NativePrintOptions, Option<Vec<u8>>)> {
        use std::sync::mpsc::TryRecvError;
        let prep = self.print_studio.dialog_prep.as_ref()?;
        // Compare by reference while waiting for the driver. Whole-book polling
        // must not clone every sheet's headers, page breaks and print settings.
        let matches_sources = self.system_print_sources()
            .map(|s| (s.identity, s.cell_version(), s.display_style_revision(), &s.page))
            .eq(prep.sources.iter().map(|(id, v, rev, page)| (*id, v, *rev, page)));
        if !matches_sources || prep.target != self.system_print_target() {
            self.print_studio.dialog_prep = None;
            self.status = crate::i18n::pick(
                "打印内容或设置已改变，请重新打开系统打印对话框",
                "The sheet or print settings changed. Open the system Print dialog again",
            )
            .into();
            return None;
        }
        if !cfg!(test) && !native_print::can_open_dialog() {
            return None;
        }
        let settings = match prep.rx.try_recv() {
            Ok(settings) => settings,
            Err(TryRecvError::Empty) if prep.started.elapsed() < PRINTER_WAIT => return None,
            // 打印机没有响应，仍让用户在对话框里改选别的打印机，已选过的驱动设置照样带上。
            Err(_) => prep.target.options.devmode_override.as_ref().map(|d| d.bytes.clone()),
        };
        let prep = self.print_studio.dialog_prep.take()?;
        self.status.clear();
        Some((prep.target.options, settings))
    }

    fn open_system_print(&mut self, options: native_print::NativePrintOptions, settings: Option<&[u8]>) {
        match native_print::system_print_dialog(&options, settings) {
            Ok(Some(selection)) => {
                match selection.settings.job_controls() {
                    Ok((copies, duplex, collate)) => {
                        self.dialogs.page_setup.print_copies = copies.into();
                        self.print_studio.duplex = duplex;
                        self.print_studio.collate = collate;
                    }
                    Err(err) => { self.status = err.to_string(); return; }
                }
                self.dialogs.page_setup.page_setup_printer = selection.settings.printer.clone();
                self.print_studio.devmode_override = Some(selection.settings);
                if selection.print {
                    self.print_to_printer_native();
                } else {
                    self.status = crate::i18n::pick("系统打印设置已应用", "System print settings applied").into();
                }
            }
            Ok(None) => {}
            Err(err) => {
                self.status = if crate::i18n::is_en() {
                    format!("System Print dialog: {err:#}")
                } else {
                    format!("系统打印对话框：{err:#}")
                };
            }
        }
    }

    /// 原生 Windows GDI 硬件矢量打印（支持当前工作表 / 整个工作簿 / 选区 + 非连续页码 + 双面/逐份/黑白）
    pub(crate) fn print_to_printer_native(&mut self) {
        let range_text = self.print_studio.page_range_text.clone();
        self.print_pages_native(self.print_studio.scope, self.print_regions(), range_text);
    }

    /// Print from the Page Setup window, which shows neither the scope nor the page list of the
    /// print preview.
    pub(crate) fn print_sheet_native(&mut self) {
        self.print_pages_native(0, Vec::new(), String::new());
    }

    fn print_pages_native(&mut self, scope: u8, regions: Vec<sheetcore::print::PrintRect>, range_text: String) {
        #[cfg(test)]
        if let Some(calls) = &mut self.print_studio.preview_test_print_calls {
            *calls += 1;
            return;
        }
        if self.app.outputs.is_printing() || !print_values_ready(self) {
            return;
        }
        let en = crate::i18n::is_en();
        let opts = self.printer_options(scope);
        let print_range = self.dialogs.page_setup.print_range;
        let preview_page = self.dialogs.page_setup.preview_page;
        let print_from = self.dialogs.page_setup.print_from;
        let print_to = self.dialogs.page_setup.print_to;
        let wb_snap = self.wb.clone();
        let si = self.sheet_idx;
        let doc_title = wb_snap.title();
        #[cfg(test)]
        if self.print_studio.test_printed.is_some() {
            let plan = build_native_print_plan(
                &wb_snap, si, scope, &regions, print_range, preview_page, print_from, print_to,
                &range_text, en,
            );
            self.print_studio.test_printed = Some(match plan {
                Ok(plan) => NativePrintPageStream::new(&wb_snap, plan.sheets)
                    .map(|p| p.unwrap().out.texts.iter().map(|t| t.text.to_string()).collect())
                    .collect(),
                Err(err) => vec![vec![err]],
            });
            return;
        }

        let run_print = move || -> Result<String, String> {
            let plan = build_native_print_plan(
                &wb_snap,
                si,
                scope,
                &regions,
                print_range,
                preview_page,
                print_from,
                print_to,
                &range_text,
                en,
            )?;
            let media_specs = plan.media_specs;
            let stream = NativePrintPageStream::new(&wb_snap, plan.sheets);
            native_print::print_pages_gdi_streaming(&doc_title, &media_specs, stream, &opts)
                .map_err(|e| format!("{e:#}"))
        };

        if cfg!(test) || std::env::var_os("SC_PRINT_EXIT").is_some() {
            match run_print() {
                Ok(msg) => self.status = msg,
                Err(err) => {
                    self.status = if en {
                        format!("Print failed: {err}")
                    } else {
                        format!("打印失败：{err}")
                    };
                }
            }
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.app.outputs.register_print(self.doc_uid, &self.wb, rx);
        self.status = if en {
            "Submitting print job via native vector driver…"
        } else {
            "正在通过原生矢量驱动提交打印任务…"
        }
        .into();
        crate::bg_gate::spawn_named("cellan-print-studio", move || {
            let _ = tx.send(run_print());
        });
    }

    /// 导出整本工作簿（所有可见表 + PDF 书签目录 `/Outlines`）
    pub(crate) fn export_workbook_pdf_dialog(&mut self) {
        if !print_values_ready(self) {
            return;
        }
        let en = crate::i18n::is_en();
        let Some(path) = crate::native_dialog::FileDialog::new()
            .set_file_name(if en {
                format!("{}_Workbook.pdf", self.wb.title())
            } else {
                format!("{}_整簿.pdf", self.wb.title())
            })
            .add_filter(if en { "PDF Document" } else { "PDF 文档" }, &["pdf"])
            .save_file()
        else {
            return;
        };
        if let Some(target) = self.selected_export_target(&path) { self.export_workbook_pdf_selected(target); }
    }

    /// 导出整本工作簿到指定 PDF 路径
    pub(crate) fn export_workbook_pdf_to(&mut self, path: &Path) {
        if let Some(target) = self.capture_export_target(path) { self.export_workbook_pdf_selected(target); }
    }

    fn export_workbook_pdf_selected(&mut self, target: sheetcore::xlsx::SaveTarget) {
        if !print_values_ready(self) {
            return;
        }
        let en = crate::i18n::is_en();
        let path = target.path();
        let async_eligible = !cfg!(test)
            && std::env::var_os("SC_EXPORT_PDF").is_none()
            && std::env::var_os("SC_EXPORT_PDF_EXIT").is_none();
        if async_eligible {
            let snapshot = self.wb.clone();
            self.status = if en {
                format!("Exporting workbook PDF {} in background…", path.display())
            } else {
                format!("正在后台导出整簿 PDF {}…", path.display())
            };
            let scope = crate::output_jobs::PdfScope::Workbook;
            if let Err(msg) = self.app.outputs.start_pdf(self.doc_uid, snapshot, target, scope, None) {
                self.status = msg;
            }
            return;
        }
        match build_pdf_font_pack() {
            Ok(pack) => {
                match target.write_export(|stage| sheetcore::print::export_workbook_pdf_with_pack(
                    &self.wb,
                    stage,
                    pack,
                    self.wb.path.as_deref(),
                )) {
                    Ok(n) => {
                        self.status = if en {
                            let unit = if n == 1 { "page" } else { "pages" };
                            format!(
                                "Exported workbook PDF ({n} {unit}, with bookmarks): {}",
                                path.display()
                            )
                        } else {
                            format!("已导出整簿 PDF（共 {n} 页，含书签目录）：{}", path.display())
                        };
                    }
                    Err(e) => {
                        self.status = if en {
                            format!("Workbook PDF export failed: {e:#}")
                        } else {
                            format!("整簿导出失败：{e:#}")
                        };
                    }
                }
            }
            Err(e) => {
                self.status = if en {
                    format!("Export failed: font initialization failed ({e:#})")
                } else {
                    format!("导出失败：字体初始化失败 {e:#}")
                };
            }
        }
    }

    /// 打印工作室按当前作用域 & 自定义页码范围导出 PDF
    pub(crate) fn export_pdf_from_studio_dialog(&mut self) {
        if self.print_studio.scope == 1 {
            self.export_workbook_pdf_dialog();
            return;
        }
        if !print_values_ready(self) {
            return;
        }
        let Some(path) = crate::native_dialog::FileDialog::new()
            .set_file_name(format!("{}.pdf", self.wb.title()))
            .add_filter(crate::i18n::pick("PDF 文档", "PDF Document"), &["pdf"])
            .save_file()
        else {
            return;
        };
        if let Some(target) = self.selected_export_target(&path) { self.export_pdf_from_studio_selected(target); }
    }

    pub(crate) fn export_pdf_from_studio_to(&mut self, path: &Path) {
        if let Some(target) = self.capture_export_target(path) { self.export_pdf_from_studio_selected(target); }
    }

    fn export_pdf_from_studio_selected(&mut self, target: sheetcore::xlsx::SaveTarget) {
        if self.print_studio.scope == 1 {
            self.export_workbook_pdf_selected(target);
            return;
        }
        if !print_values_ready(self) {
            return;
        }
        let en = crate::i18n::is_en();
        let path = target.path();
        let wb_snap = self.wb.clone();
        let si = self.sheet_idx;
        let regions = self.print_regions();
        let eff_pdf_page = sheetcore::print::effective_page_setup(&wb_snap, si);
        let total = sheetcore::print::paginate_preview_regions(&wb_snap.sheets[si], &eff_pdf_page, &regions)
            .total_pages()
            .max(1);
        let indices = if self.dialogs.page_setup.print_range == 0 {
            None
        } else {
            let list = selected_page_indices(
                self.dialogs.page_setup.print_range,
                self.dialogs.page_setup.preview_page,
                self.dialogs.page_setup.print_from,
                self.dialogs.page_setup.print_to,
                &self.print_studio.page_range_text,
                total,
            );
            if list.is_empty() {
                self.status = if en {
                    let unit = if total == 1 { "page" } else { "pages" };
                    format!(
                        "Export failed: invalid custom page range or out of bounds ({total} {unit} total)"
                    )
                } else {
                    format!("导出失败：自定义页码范围无效或超出总页数（共 {total} 页）")
                };
                return;
            }
            Some(list)
        };
        let async_eligible = !cfg!(test)
            && std::env::var_os("SC_EXPORT_PDF").is_none()
            && std::env::var_os("SC_EXPORT_PDF_EXIT").is_none();
        if async_eligible {
            self.status = if en {
                format!("Exporting PDF {} in background…", path.display())
            } else {
                format!("正在后台导出 PDF {}…", path.display())
            };
            let scope = if regions.is_empty() {
                crate::output_jobs::PdfScope::Sheet(si, indices)
            } else {
                crate::output_jobs::PdfScope::Selection(si, indices, regions)
            };
            if let Err(msg) = self.app.outputs.start_pdf(self.doc_uid, wb_snap, target, scope, None) {
                self.status = msg;
            }
            return;
        }
        let pack = match build_pdf_font_pack() {
            Ok(p) => p,
            Err(e) => {
                self.status = if en {
                    format!("Export failed: font initialization failed ({e:#})")
                } else {
                    format!("导出失败：字体初始化失败 {e:#}")
                };
                return;
            }
        };
        match target.write_export(|stage| sheetcore::print::export_pdf_areas_with_pack(
            &wb_snap,
            si,
            stage,
            pack,
            wb_snap.path.as_deref(),
            indices.as_deref(),
            &regions,
        )) {
            Ok(n) => {
                self.status = if en {
                    let unit = if n == 1 { "page" } else { "pages" };
                    format!("Exported PDF ({n} {unit}): {}", path.display())
                } else {
                    format!("已导出 PDF（共 {n} 页）：{}", path.display())
                };
            }
            Err(e) => {
                self.status = if en {
                    format!("Export failed: {e:#}")
                } else {
                    format!("导出失败：{e:#}")
                };
            }
        }
    }

    /// 导出当前预览页为 150/300 DPI 出版级高清 PNG（全程后台线程光栅化/编码/落盘，优先复用预览缓存 `Arc<Out>`）
    pub(crate) fn export_current_page_png_dialog(&mut self) {
        if self.tasks.png_export.is_some() || !print_values_ready(self) {
            return;
        }
        let en = crate::i18n::is_en();
        let page_no = self.dialogs.page_setup.preview_page + 1;
        let Some(path) = crate::native_dialog::FileDialog::new()
            .set_file_name(if en {
                format!("{}_Page{}.png", self.wb.title(), page_no)
            } else {
                format!("{}_第{}页.png", self.wb.title(), page_no)
            })
            .add_filter(if en { "High-Res PNG Image" } else { "PNG 高清图片" }, &["png"])
            .save_file()
        else {
            return;
        };
        if let Some(target) = self.selected_export_target(&path) {
            self.export_current_page_png_selected(target);
        }
    }

    /// 导出当前预览页 PNG 到指定路径（后台异步执行）
    pub(crate) fn export_current_page_png_to(&mut self, path: &Path) {
        if self.tasks.png_export.is_some() {
            return;
        }
        if let Some(target) = self.capture_export_target(path) {
            self.export_current_page_png_selected(target);
        }
    }

    fn export_current_page_png_selected(&mut self, target: sheetcore::xlsx::SaveTarget) {
        if self.tasks.png_export.is_some() || !print_values_ready(self) {
            return;
        }
        self.flush_watermark_draft();
        let en = crate::i18n::is_en();
        let dpi = self.print_studio.png_dpi;
        let (_, eff_setup) = self.current_studio_effective_setup();
        let cache_key = self.preview_cache_key(&eff_setup);
        let req_page = self.dialogs.page_setup.preview_page;
        let cached_hit = self
            .caches
            .normal_page_breaks
            .print_preview
            .as_ref()
            .filter(|c| c.key == cache_key)
            .and_then(|c| {
                let pi = req_page.min(c.layout.total_pages().saturating_sub(1));
                c.page_ops
                    .get(&pi)
                    .map(|(_, out)| (c.layout.page_size, out.clone()))
            });
        let source = match cached_hit {
            Some((page_size, out)) => crate::document_tasks::PngExportSource::Cached { page_size, out },
            None => crate::document_tasks::PngExportSource::RenderInBackground {
                wb: self.wb.clone(),
                sheet_idx: self.sheet_idx,
                setup: eff_setup,
                regions: cache_key.10.1,
                req_page,
            },
        };
        let path_disp = target.path().display().to_string();
        self.status = if en {
            format!("Exporting {dpi} DPI PNG {path_disp} in background…")
        } else {
            format!("正在后台导出 {dpi} DPI 高清 PNG {path_disp}…")
        };
        self.tasks.start_png_export_async(source, dpi, target);
    }

    fn flush_watermark_draft(&mut self) {
        let draft_key = self.print_studio_draft_key();
        if let Some((key, wm)) = self.print_studio.watermark_draft.take()
            && key == draft_key
            && self.wb.sheet(self.sheet_idx).page.watermark != wm
        {
            self.set_page(move |p| p.watermark = wm.clone());
        }
    }

    pub(crate) fn image_export_view(&self) -> crate::image_export::ImageExportView<'_> {
        crate::image_export::ImageExportView {
            doc_uid: self.doc_uid,
            doc_gen: self.doc_gen,
            wb_epoch: self.workspace.wb_epoch,
            wb: &self.wb,
            sheet_idx: self.sheet_idx,
            sel_rects: self.sel_rects(),
            needs_formula_refresh: !self.wb.calc_manual
                && (self.wb.calc_pending || self.tasks.has_pending_calculation(false)),
            default_folder: self
                .wb
                .path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf),
        }
    }

    /// 打开「导出高清图片」工作台（整表高清长图 / 选区高清图 / 全部页批量导出 PNG & JPG）。
    pub(crate) fn open_image_export_dialog(
        &mut self,
        mode: Option<crate::image_export::ImageExportMode>,
    ) {
        if !self.finish_pending_edit() {
            return;
        }
        self.flush_watermark_draft();
        let target_mode = mode.unwrap_or(crate::image_export::ImageExportMode::SheetLongImage);
        let doc_uid = self.doc_uid;
        let wb_epoch = self.workspace.wb_epoch;
        if let Some(panel) = self
            .print_studio
            .image_export
            .as_mut()
            .and_then(|st| st.panel.as_mut())
            && panel.matches_doc(doc_uid, wb_epoch)
        {
            if let Some(m) = mode
                && panel.job.is_none()
            {
                panel.config.mode = m;
                panel.error.clear();
                panel.last_result = None;
            }
            return;
        }
        let panel = {
            let view = self.image_export_view();
            crate::image_export::ImageExportPanel::new(&view, target_mode)
        };
        let state = self.print_studio.image_export.get_or_insert_with(Box::default);
        state.panel = Some(panel);
    }

    /// 一键将当前选区复制为高清图片到剪贴板（2x 高清白底，后台非阻塞执行）。
    pub(crate) fn copy_selection_as_image_quick(&mut self) {
        if !self.finish_pending_edit() {
            return;
        }
        self.flush_watermark_draft();
        let doc_uid = self.doc_uid;
        if self
            .print_studio
            .image_export
            .as_ref()
            .is_some_and(|st| st.has_active_job_for(doc_uid))
        {
            self.status = crate::i18n::pick(
                "当前工作簿已有图片导出任务正在进行中…",
                "An image export task is already running for this workbook…",
            )
            .into();
            return;
        }
        let sel_rects = self.sel_rects();
        let needs_formula_refresh = !self.wb.calc_manual
            && (self.wb.calc_pending || self.tasks.has_pending_calculation(false));
        let sh = self.wb.sheet(self.sheet_idx);
        let mut cfg = crate::image_export::ImageExportConfig::from_sheet(
            sh,
            crate::image_export::ImageExportMode::SelectionImage,
        );
        cfg.clarity = crate::image_export::ClarityTier::X2;
        cfg.transparent_bg = false;
        let est = crate::image_export::compute_export_estimate(
            &self.wb,
            self.sheet_idx,
            &sel_rects,
            &cfg,
            None,
        );
        if let Some(reason) = est.blocker {
            self.status = reason;
            return;
        }
        if est.over_clipboard_cap {
            self.status = crate::i18n::pick(
                "选区像素超过剪贴板安全上限，请打开「导出选区高清图」降低倍率或保存为文件",
                "Selection exceeds clipboard safety limit; open Export Selection to lower clarity or save to file",
            )
            .into();
            return;
        }
        let job = crate::image_export::spawn_image_export(crate::image_export::ImageExportRequest {
            doc_uid,
            book: self.wb.clone(),
            sheet_idx: self.sheet_idx,
            sel_rects,
            needs_formula_refresh,
            config: cfg,
            dest: crate::image_export::ExportDestination::Clipboard,
            #[cfg(test)]
            test_on_step: None,
        });
        let state = self.print_studio.image_export.get_or_insert_with(Box::default);
        state.push_bg_job(job);
        self.status = crate::i18n::pick(
            "正在后台生成选区高清图并复制到剪贴板…",
            "Rendering selection HD image to clipboard in background…",
        )
        .into();
    }

    fn apply_bg_image_export_result(
        &mut self,
        owner_uid: u64,
        res: Result<crate::image_export::ImageExportOutcome, String>,
    ) {
        if owner_uid == self.doc_uid {
            match res {
                Ok(outcome) => {
                    self.status = outcome.summary_message();
                }
                Err(err) => {
                    self.status = if crate::i18n::is_en() {
                        format!("Image export failed: {err}")
                    } else {
                        format!("图片导出失败：{err}")
                    };
                    self.doc.load.push_notice(crate::NoticeBanner {
                        level: crate::NoticeLevel::Error,
                        title: crate::i18n::pick("图片导出失败", "Image export failed").into(),
                        detail: err,
                        actions: Vec::new(),
                        tag: Some("image_export_err"),
                        target_doc_uid: Some(owner_uid),
                    });
                }
            }
            return;
        }
        for tab in &mut self.workspace.tabs {
            if let crate::doc_session::TabSlot::Parked(doc) = tab
                && doc.core.doc_uid == owner_uid
            {
                match res {
                    Ok(crate::image_export::ImageExportOutcome::Cancelled) => {}
                    Ok(outcome) => {
                        doc.state.load.push_notice(crate::NoticeBanner {
                            level: crate::NoticeLevel::Info,
                            title: crate::i18n::pick("后台图片导出已完成", "Background image export finished")
                                .into(),
                            detail: outcome.summary_message(),
                            actions: Vec::new(),
                            tag: Some("image_export_done"),
                            target_doc_uid: Some(owner_uid),
                        });
                    }
                    Err(err) => {
                        doc.state.load.push_notice(crate::NoticeBanner {
                            level: crate::NoticeLevel::Error,
                            title: crate::i18n::pick("图片导出失败", "Image export failed").into(),
                            detail: err,
                            actions: Vec::new(),
                            tag: Some("image_export_err"),
                            target_doc_uid: Some(owner_uid),
                        });
                    }
                }
                break;
            }
        }
    }

    /// 每帧轮询所有标签的后台图片导出任务，并在弹窗打开时绘制「导出高清图片」工作台。
    pub(crate) fn poll_and_draw_image_export(&mut self, ctx: &egui::Context) {
        let finished = self
            .print_studio
            .image_export
            .as_mut()
            .map(|st| st.poll_bg_jobs(ctx))
            .unwrap_or_default();
        for (uid, res) in finished {
            self.apply_bg_image_export_result(uid, res);
        }

        let Some(mut panel) = self
            .print_studio
            .image_export
            .as_mut()
            .and_then(|st| st.panel.take())
        else {
            return;
        };
        if !panel.matches_doc(self.doc_uid, self.workspace.wb_epoch) {
            if let Some(job) = panel.job.take()
                && let Some(st) = self.print_studio.image_export.as_mut()
            {
                st.push_bg_job(job);
            }
            return;
        }

        let (event, finished_status) = {
            let view = self.image_export_view();
            panel.show(ctx, &view)
        };
        if let Some(msg) = finished_status {
            self.status = msg;
        }

        match event {
            crate::image_export::ImageExportEvent::None => {}
            crate::image_export::ImageExportEvent::Close => {
                return;
            }
            crate::image_export::ImageExportEvent::RunInBackground => {
                if let Some(job) = panel.job.take()
                    && let Some(st) = self.print_studio.image_export.as_mut()
                {
                    st.push_bg_job(job);
                }
                self.status = crate::i18n::pick(
                    "图片导出已转入后台运行，完成后将自动提示",
                    "Image export moved to background",
                )
                .into();
                return;
            }
            crate::image_export::ImageExportEvent::PickBatchFolder => {
                let mut dlg = crate::native_dialog::FileDialog::new();
                if let Some(dir) = &panel.batch_folder {
                    dlg = dlg.set_directory(dir);
                }
                if let Some(folder) = dlg.pick_folder() {
                    panel.batch_folder = Some(folder);
                    panel.error.clear();
                }
            }
            crate::image_export::ImageExportEvent::StartSingleSave => {
                if self
                    .print_studio
                    .image_export
                    .as_ref()
                    .is_some_and(|st| {
                        st.bg_job_count_for(self.doc_uid)
                            >= crate::image_export::MAX_BG_JOBS_PER_DOC
                    })
                {
                    panel.error = crate::i18n::pick(
                        "当前工作簿已有过多图片导出任务正在后台运行，请等待部分完成后重试",
                        "Too many background image exports running for this workbook; wait for one to finish",
                    )
                    .into();
                } else {
                    let en = crate::i18n::is_en();
                    let default_name = crate::image_export::default_single_filename(
                        &self.wb,
                        self.sheet_idx,
                        &panel.config,
                    );
                    let (filter_name, exts): (&str, &[&str]) = match panel.config.format {
                        crate::image_export::ImageFormat::Png => (
                            if en { "PNG Image" } else { "PNG 高清图片" },
                            &["png"],
                        ),
                        crate::image_export::ImageFormat::Jpeg => (
                            if en { "JPEG Image" } else { "JPEG 图片" },
                            &["jpg", "jpeg"],
                        ),
                    };
                    if let Some(path) = crate::native_dialog::FileDialog::new()
                        .set_file_name(&default_name)
                        .add_filter(filter_name, exts)
                        .save_file()
                    {
                        if let Some(target) = self.selected_export_target(&path) {
                            let view = self.image_export_view();
                            panel.start_single_file(&view, target);
                            ctx.request_repaint();
                        }
                    }
                }
            }
            crate::image_export::ImageExportEvent::StartClipboardCopy => {
                if self
                    .print_studio
                    .image_export
                    .as_ref()
                    .is_some_and(|st| {
                        st.bg_job_count_for(self.doc_uid)
                            >= crate::image_export::MAX_BG_JOBS_PER_DOC
                    })
                {
                    panel.error = crate::i18n::pick(
                        "当前工作簿已有过多图片导出任务正在后台运行，请等待部分完成后重试",
                        "Too many background image exports running for this workbook; wait for one to finish",
                    )
                    .into();
                } else {
                    let view = self.image_export_view();
                    panel.start_clipboard(&view);
                    ctx.request_repaint();
                }
            }
            crate::image_export::ImageExportEvent::StartBatchFolder => {
                if self
                    .print_studio
                    .image_export
                    .as_ref()
                    .is_some_and(|st| {
                        st.bg_job_count_for(self.doc_uid)
                            >= crate::image_export::MAX_BG_JOBS_PER_DOC
                    })
                {
                    panel.error = crate::i18n::pick(
                        "当前工作簿已有过多图片导出任务正在后台运行，请等待部分完成后重试",
                        "Too many background image exports running for this workbook; wait for one to finish",
                    )
                    .into();
                } else {
                    let view = self.image_export_view();
                    panel.start_batch_folder(&view);
                    ctx.request_repaint();
                }
            }
            crate::image_export::ImageExportEvent::OpenFile(path) => {
                if let Err(err) = crate::image_export::open_file_in_shell(&path) {
                    panel.error = err;
                }
            }
            crate::image_export::ImageExportEvent::RevealPath(path) => {
                if let Err(err) = crate::image_export::reveal_in_explorer(&path) {
                    panel.error = err;
                }
            }
        }

        if let Some(st) = self.print_studio.image_export.as_mut() {
            st.panel = Some(panel);
        }
    }

    /// 超越 Excel / WPS 的一体化打印与出版工作室 (`Ctrl+P`)
    pub(crate) fn draw_print_studio(&mut self, ctx: &egui::Context) {
        if !self.dialogs.page_setup.print_preview {
            self.print_studio.drag_margins = None;
            self.print_studio.watermark_draft = None;
            if !self.print_studio.preview_textures.is_empty() {
                self.print_studio.preview_textures.clear();
            }
            self.poll_and_draw_image_export(ctx);
            return;
        }
        // 页面设置进入表格区域拾取模式时暂隐打印预览外壳（保留状态与纹理缓存），拾取完成立即恢复。
        if self.dialogs.page_setup.page_setup_open && self.dialogs.page_setup.ui.picking.is_some() {
            return;
        }
        self.print_studio
            .preview_textures
            .sync_doc(self.doc_uid, self.workspace.wb_epoch);
        let draft_key = self.print_studio_draft_key();
        if self
            .print_studio
            .drag_margins
            .is_some_and(|(key, _)| key != draft_key)
        {
            self.print_studio.drag_margins = None;
        }
        if self
            .print_studio
            .watermark_draft
            .as_ref()
            .is_some_and(|(key, _)| *key != draft_key)
        {
            self.print_studio.watermark_draft = None;
        }
        let child_modal_open = self.dialogs.page_setup.page_setup_open
            || self.dialogs.page_setup.hf_dlg
            || self.print_studio.has_open_image_export_dialog();
        let mut open = true;
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let studio_w = if en { 1120.0_f32 } else { 1080.0_f32 };
        let studio = ui_kit::window(ctx, tr("打印与出版工作室", "Print & Publish Studio"), studio_w)
            .open(&mut open)
            .dismissible(!child_modal_open)
            .default_size([studio_w, 700.0_f32])
            .min_width(if en { 736.0 } else { 708.0 })
            .resizable(true)
            .collapsible(false);
        // Do not paginate, read a cached page or dispatch a print job until adoption.
        // The regular document scheduler continues to run between preview frames.
        let readiness = calculation_readiness(&self.wb, &self.doc.calc, &self.tasks);
        if let Some(reason) = readiness.blocking_reason() {
            studio.show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if matches!(readiness, CalculationReadiness::Pending) {
                        ui.spinner();
                        ui.label(tr(
                            "公式计算完成后将自动显示打印预览。",
                            "Print preview will appear when calculation finishes.",
                        ));
                    } else {
                        ui.label(reason);
                    }
                });
                if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                    open = false;
                }
            });
            if !open {
                self.flush_watermark_draft();
            }
            self.finish_print_studio_frame(ctx, open);
            return;
        }
        let mut do_print = false;
        let mut do_export_pdf = false;
        let mut do_export_png = false;
        let mut do_open_image_export = false;
        let mut do_page_setup_tab: Option<u8> = None;
        let mut do_refresh_printers = false;
        let mut do_system_print = false;
        let mut goto_page: Option<usize> = None;

        if !self.print_studio.printers_requested {
            self.refresh_printers();
        }
        let printing_now = self.app.outputs.is_printing();
        let exporting_png = self.tasks.png_export.is_some();

        let (base_setup, eff_setup) = self.current_studio_effective_setup();
        let (layout, ops_cur, total) =
            self.cached_preview_layout_and_ops(&eff_setup, self.dialogs.page_setup.preview_page);
        let page_no = self.dialogs.page_setup.preview_page.min(total - 1);
        let page_scale = layout.page_scale(page_no);
        let (pw, ph) = layout.page_size;
        let margins = eff_setup.margins;

        // 双页对开时准备下一页绘制指令（命中 PrintPreviewCache 缓存，不每帧重算）
        let ops_next: Option<(usize, std::sync::Arc<Out>)> =
            if self.print_studio.facing_pages && page_no + 1 < total {
                let next_i = page_no + 1;
                Some((next_i, self.cached_preview_page_ops(&layout, next_i)))
            } else {
                None
            };

        let visible_sheets_count = self.wb.sheets.iter().filter(|s| !s.hidden).count().max(1);
        let mut margin_commit: Option<[f32; 4]> = None;
        let left_panel_w = if en { 324.0_f32 } else { 296.0_f32 };

        let (raw_hdr_cur, raw_ftr_cur) = eff_setup.header_footer_for_page(page_no + 1);
        let show_hf_guides = (!raw_hdr_cur.is_empty(), !raw_ftr_cur.is_empty());

        studio
            .scrollable(false)
            .show(ctx, |ui| {
                let pal = crate::theme::palette();
                studio_panels(ui, left_panel_w, |ui, panel_top, body_h| {
                    // The vertical separator takes the entire row height, even
                    // when the two scroll areas are already shorter.
                    ui.set_max_height(body_h);
                    // ==================== 左侧控制面板（可独立滚动，Fluent 卡片分组） ====================
                    ui.vertical(|ui| {
                        ui.set_width(left_panel_w);
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                        // 主操作栏：原生打印 / 导出 PDF / 高清 PNG
                        ui.horizontal(|ui| {
                            if printing_now {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new(tr("打印提交中…", "Printing…")).size(12.0),
                                );
                            } else if ui.add_enabled_ui(!child_modal_open, |ui| {
                                ui_kit::primary_button(ui, tr("立即打印", "Print")).clicked()
                            }).inner {
                                do_print = true;
                            }
                            if ui_kit::secondary_button(ui, tr("导出 PDF…", "Export PDF…"))
                                .clicked()
                            {
                                do_export_pdf = true;
                            }
                            if exporting_png {
                                ui.spinner();
                                ui.label(egui::RichText::new("PNG…").size(12.0));
                            } else if ui_kit::secondary_button(ui, "PNG…")
                                .on_hover_text(tr(
                                    "将当前页导出为高分辨率 PNG 出版图",
                                    "Export the current page as a high-resolution PNG image",
                                ))
                                .clicked()
                            {
                                do_export_png = true;
                            }
                        });

                        // WPS 风格常驻直达栏（无需滚到底部即可一键进入页面设置、页眉页脚、打印标题与高清图片导出）
                        ui.horizontal_wrapped(|ui| {
                            let ps_btn_resp = ui_kit::compact_button(
                                ui,
                                tr("页面设置…", "Page Setup…"),
                            )
                            .on_hover_text(tr(
                                "打开 WPS 风格完整页面设置（页面、页边距、页眉/页脚、工作表）",
                                "Open full Page Setup (Page, Margins, Header/Footer, Sheet)",
                            ));
                            #[cfg(test)]
                            {
                                self.print_studio.last_page_setup_btn_rect =
                                    Some((ps_btn_resp.rect, ui.clip_rect()));
                            }
                            if ps_btn_resp.clicked() {
                                do_page_setup_tab = Some(0);
                            }
                            if ui_kit::compact_button(ui, tr("页眉/页脚…", "Header/Footer"))
                                .on_hover_text(tr(
                                    "打开页面设置「页眉/页脚」页签（预设 + 三区可视化编辑）",
                                    "Open Page Setup Header/Footer tab",
                                ))
                                .clicked()
                            {
                                do_page_setup_tab = Some(2);
                            }
                            if ui_kit::compact_button(ui, tr("打印标题…", "Print Titles"))
                                .on_hover_text(tr(
                                    "设置打印区域、顶端标题行、左侧标题列与分页符",
                                    "Configure print area, repeat rows/columns, and page breaks",
                                ))
                                .clicked()
                            {
                                do_page_setup_tab = Some(3);
                            }
                            if ui_kit::compact_button(ui, tr("长图/批量图…", "HD Images…"))
                                .on_hover_text(tr(
                                    "导出整表高清长图、选区图片或全部页批量 PNG/JPG",
                                    "Export sheet long image, selection image, or batch PNG/JPG pages",
                                ))
                                .clicked()
                            {
                                do_open_image_export = true;
                            }
                        });

                        // 超越 Excel：智能可读性预警（自动缩放过小时给出友好建议与一键修复）
                        if page_scale < 0.65 {
                            egui::Frame::NONE
                                .fill(pal.warn_bg)
                                .stroke(Stroke::new(1.0f32, pal.warn_border()))
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal_wrapped(|ui| {
                                        let (icon_rect, _) = ui.allocate_exact_size(
                                            Vec2::splat(14.0),
                                            Sense::hover(),
                                        );
                                        crate::ui_icons::draw_warn_vector(
                                            ui.painter(),
                                            icon_rect,
                                            pal.warn_fg,
                                        );
                                        ui.label(
                                            egui::RichText::new(if en {
                                                format!(
                                                    "Scale is {:.0}% — text may be small",
                                                    page_scale * 100.0
                                                )
                                            } else {
                                                format!(
                                                    "当前缩放 {:.0}%，字号偏小",
                                                    page_scale * 100.0
                                                )
                                            })
                                            .size(12.0)
                                            .color(pal.warn_fg),
                                        );
                                        if !base_setup.landscape
                                            && ui_kit::compact_button(
                                                ui,
                                                tr("一键切横向", "Switch to Landscape"),
                                            )
                                            .clicked()
                                        {
                                            self.set_page(|p| p.landscape = true);
                                        }
                                    });
                                });
                        }

                        ui.separator();

                        let controls_h = (panel_top + body_h - ui.cursor().top() - 4.0).max(48.0);
                        ui.scope(|ui| {
                            let orig_widgets = ui.visuals().widgets.clone();
                            ui_kit::style_list_scrollbar(ui);
                            let ctrl_scroll = egui::ScrollArea::vertical()
                                .id_salt("print_studio_controls")
                                .max_height(controls_h)
                                .min_scrolled_height(0.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.visuals_mut().widgets = orig_widgets;
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                                    // 1. 打印机与硬件属性
                                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        ui_kit::dialog_section_title(
                                            ui,
                                            tr("打印机与作业", "Printer & Job"),
                                        );
                                        let default_prn_lbl =
                                            tr("系统默认打印机", "System Default Printer");
                                        let cur_prn = if self
                                            .dialogs
                                            .page_setup
                                            .page_setup_printer
                                            .is_empty()
                                        {
                                            default_prn_lbl.to_string()
                                        } else {
                                            self.dialogs.page_setup.page_setup_printer.clone()
                                        };
                                        let prn_list =
                                            self.dialogs.page_setup.page_setup_printers.clone();
                                        let mut picked_prn: Option<String> = None;
                                        let prn_combo_w =
                                            ui.available_width().clamp(180.0, if en { 290.0_f32 } else { 262.0_f32 });
                                        let prn_row_w = (prn_combo_w - 14.0).max(166.0);
                                        ui_kit::combo_box_custom(
                                            ui,
                                            "studio_printer",
                                            &cur_prn,
                                            prn_combo_w,
                                            |ui, close| {
                                                if ui_kit::combo_option_row(
                                                    ui,
                                                    default_prn_lbl,
                                                    self.dialogs
                                                        .page_setup
                                                        .page_setup_printer
                                                        .is_empty(),
                                                    prn_row_w,
                                                )
                                                .clicked()
                                                {
                                                    picked_prn = Some(String::new());
                                                    *close = true;
                                                }
                                                for p in &prn_list {
                                                    let sel = self
                                                        .dialogs
                                                        .page_setup
                                                        .page_setup_printer
                                                        == *p;
                                                    if ui_kit::combo_option_row(
                                                        ui, p, sel, prn_row_w,
                                                    )
                                                    .clicked()
                                                    {
                                                        picked_prn = Some(p.clone());
                                                        *close = true;
                                                    }
                                                }
                                            },
                                        );
                                        if let Some(p) = picked_prn {
                                            self.dialogs.page_setup.page_setup_printer = p;
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            if ui_kit::compact_button(
                                                ui,
                                                tr("刷新", "Refresh"),
                                            )
                                            .on_hover_text(tr(
                                                "重新枚举系统打印机",
                                                "Re-enumerate system printers",
                                            ))
                                            .clicked()
                                            {
                                                do_refresh_printers = true;
                                            }
                                            let sys_resp = ui
                                                .add_enabled_ui(!printing_now, |ui| {
                                                    ui_kit::compact_button(
                                                        ui,
                                                        tr("系统打印…", "System Print…"),
                                                    )
                                                    .on_hover_text(tr(
                                                        "在 Windows 中选择打印机、纸盒、双面和颜色。打印范围、各页纸型及方向使用工作室设置。",
                                                        "Choose printer, tray, duplex, and color in Windows. Print range, paper size, and orientation use Studio settings.",
                                                    ))
                                                })
                                                .inner;
                                            if !printing_now && sys_resp.clicked() {
                                                do_system_print = true;
                                            }
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("份数：", "Copies:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let mut cp =
                                                self.dialogs.page_setup.print_copies as f64;
                                            if ui_kit::spin(ui, &mut cp, 1.0, 999.0, 1.0, 56.0) {
                                                self.dialogs.page_setup.print_copies = cp as u32;
                                            }
                                            ui.checkbox(
                                                &mut self.print_studio.collate,
                                                tr("逐份打印", "Collate"),
                                            );
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("双面：", "Duplex:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let duplex_w = ui
                                                .available_width()
                                                .clamp(140.0, if en { 214.0_f32 } else { 186.0_f32 });
                                            ui_kit::combo_box(
                                                ui,
                                                "studio_duplex",
                                                &mut self.print_studio.duplex,
                                                &[
                                                    (0u8, tr("跟随打印机默认", "Printer Default")),
                                                    (1, tr("单面打印", "One-Sided")),
                                                    (
                                                        2,
                                                        tr(
                                                            "双面（长边翻转）",
                                                            "Two-Sided (Long Edge)",
                                                        ),
                                                    ),
                                                    (
                                                        3,
                                                        tr(
                                                            "双面（短边翻转）",
                                                            "Two-Sided (Short Edge)",
                                                        ),
                                                    ),
                                                ],
                                                duplex_w,
                                            );
                                        });
                                    });

                                    // 2. 打印作用域与自定义页码范围
                                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        ui_kit::dialog_section_title(
                                            ui,
                                            tr("打印范围", "Print Range"),
                                        );
                                        let wb_lbl = if en {
                                            format!("Workbook ({visible_sheets_count})")
                                        } else {
                                            format!("整个工作簿({visible_sheets_count})")
                                        };
                                        if let Some(scope) = ui_kit::dialog_segmented_pills(
                                            ui,
                                            Some(self.print_studio.scope),
                                            &[
                                                (0u8, tr("当前工作表", "Active Sheet")),
                                                (1, wb_lbl.as_str()),
                                                (2, tr("仅选区", "Selection")),
                                            ],
                                        ) {
                                            self.print_studio.scope = scope;
                                        }
                                        if self.print_studio.scope != 1 {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    egui::RichText::new(tr("页码：", "Pages:"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                );
                                                if let Some(rg) = ui_kit::dialog_segmented_pills(
                                                    ui,
                                                    Some(self.dialogs.page_setup.print_range),
                                                    &[
                                                        (0u8, tr("全部", "All")),
                                                        (1, tr("当前页", "Current")),
                                                        (2, tr("自定义", "Custom")),
                                                    ],
                                                ) {
                                                    self.dialogs.page_setup.print_range = rg;
                                                }
                                            });
                                            if self.dialogs.page_setup.print_range == 2 {
                                                ui.horizontal(|ui| {
                                                    let input_w = (ui.available_width() - 62.0)
                                                        .clamp(120.0, if en { 196.0_f32 } else { 176.0_f32 });
                                                    let _ = ui_kit::singleline_input(
                                                        ui,
                                                        &mut self.print_studio.page_range_text,
                                                        input_w,
                                                        tr(
                                                            "如 1, 3-5, 8（留空按起止页）",
                                                            "e.g. 1, 3-5, 8 (blank = from/to)",
                                                        ),
                                                    );
                                                    let cnt = selected_page_indices(
                                                        self.dialogs.page_setup.print_range,
                                                        page_no,
                                                        self.dialogs.page_setup.print_from,
                                                        self.dialogs.page_setup.print_to,
                                                        &self.print_studio.page_range_text,
                                                        total,
                                                    )
                                                    .len();
                                                    ui.label(
                                                        egui::RichText::new(if en {
                                                            let unit = if cnt == 1 {
                                                                "page"
                                                            } else {
                                                                "pages"
                                                            };
                                                            format!("{cnt} {unit}")
                                                        } else {
                                                            format!("共 {cnt} 页")
                                                        })
                                                        .size(11.0)
                                                        .weak(),
                                                    );
                                                });
                                            }
                                        } else {
                                            ui.label(
                                                egui::RichText::new(tr(
                                                    "导出 PDF 时将自动生成各工作表侧边栏书签目录",
                                                    "PDF export automatically adds sheet bookmarks in the sidebar",
                                                ))
                                                .size(11.0)
                                                .weak(),
                                            );
                                        }
                                    });

                                    // 3. 纸张、方向与页边距
                                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        ui_kit::dialog_section_title(
                                            ui,
                                            tr("纸张与版面（实时生效）", "Paper & Layout (Live)"),
                                        );
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("方向：", "Orientation:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            if let Some(land) = ui_kit::dialog_segmented_pills(
                                                ui,
                                                Some(base_setup.landscape),
                                                &[
                                                    (false, tr("纵向", "Portrait")),
                                                    (true, tr("横向", "Landscape")),
                                                ],
                                            ) {
                                                self.set_page(move |p| p.landscape = land);
                                            }
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("纸张：", "Paper:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let mut paper = base_setup.paper;
                                            let paper_w = ui
                                                .available_width()
                                                .clamp(140.0, if en { 220.0_f32 } else { 198.0_f32 });
                                            if ui_kit::combo_box(
                                                ui,
                                                "studio_paper",
                                                &mut paper,
                                                PAPER_SIZES,
                                                paper_w,
                                            ) {
                                                self.set_page(move |p| p.paper = paper);
                                            }
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("边距：", "Margins:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let near4 = |target: [f32; 4]| {
                                                (0..4).all(|i| (margins[i] - target[i]).abs() < 0.03)
                                            };
                                            let margin_preset = if near4([0.7, 0.7, 0.75, 0.75]) {
                                                Some(0u8)
                                            } else if near4([0.25, 0.25, 0.75, 0.75]) {
                                                Some(1u8)
                                            } else if near4([1.0, 1.0, 1.0, 1.0]) {
                                                Some(2u8)
                                            } else {
                                                None
                                            };
                                            if let Some(picked) = ui_kit::dialog_segmented_pills(
                                                ui,
                                                margin_preset,
                                                &[
                                                    (0u8, tr("常规", "Normal")),
                                                    (1, tr("窄", "Narrow")),
                                                    (2, tr("宽", "Wide")),
                                                ],
                                            ) {
                                                self.print_studio.drag_margins = None;
                                                self.set_page(move |p| match picked {
                                                    1 => {
                                                        p.margins =
                                                            [0.25, 0.25, 0.75, 0.75, 0.3, 0.3];
                                                    }
                                                    2 => {
                                                        p.margins = [1.0, 1.0, 1.0, 1.0, 0.5, 0.5];
                                                    }
                                                    _ => {
                                                        p.margins =
                                                            [0.7, 0.7, 0.75, 0.75, 0.3, 0.3];
                                                    }
                                                });
                                            }
                                            if ui_kit::compact_button(ui, tr("自定义…", "Custom…"))
                                                .on_hover_text(tr(
                                                    "在页面设置「页边距」页签精细调整上下左右及页眉页脚边距",
                                                    "Fine-tune margins and centering in Page Setup",
                                                ))
                                                .clicked()
                                            {
                                                do_page_setup_tab = Some(1);
                                            }
                                        });
                                        ui.label(
                                            egui::RichText::new(if en {
                                                format!(
                                                    "T {:.0} · B {:.0} · L {:.0} · R {:.0} mm",
                                                    margins[2] * 25.4,
                                                    margins[3] * 25.4,
                                                    margins[0] * 25.4,
                                                    margins[1] * 25.4
                                                )
                                            } else {
                                                format!(
                                                    "上 {:.0} · 下 {:.0} · 左 {:.0} · 右 {:.0} mm",
                                                    margins[2] * 25.4,
                                                    margins[3] * 25.4,
                                                    margins[0] * 25.4,
                                                    margins[1] * 25.4
                                                )
                                            })
                                            .size(11.0)
                                            .color(pal.text_muted),
                                        );
                                    });

                                    // 4. 缩放与分页顺序
                                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                        ui_kit::dialog_section_title(
                                            ui,
                                            tr("一键适应缩放", "Scaling"),
                                        );
                                        let fit_mode = if !base_setup.fit_to_page {
                                            0u8
                                        } else if base_setup.fit_width == 1
                                            && base_setup.fit_height == 1
                                        {
                                            1
                                        } else if base_setup.fit_width == 1
                                            && base_setup.fit_height == 0
                                        {
                                            2
                                        } else if base_setup.fit_width == 0
                                            && base_setup.fit_height == 1
                                        {
                                            3
                                        } else {
                                            4
                                        };
                                        let row_w = ui.available_width();
                                        for (m, lbl) in [
                                            (
                                                0u8,
                                                tr("无缩放（按实际比例）", "No Scaling (Actual Size)"),
                                            ),
                                            (
                                                1,
                                                tr(
                                                    "调整为一页 (1×1)",
                                                    "Fit Sheet on One Page (1×1)",
                                                ),
                                            ),
                                            (
                                                2,
                                                tr(
                                                    "所有列缩为一页宽",
                                                    "Fit All Columns on One Page",
                                                ),
                                            ),
                                            (
                                                3,
                                                tr("所有行缩为一页高", "Fit All Rows on One Page"),
                                            ),
                                        ] {
                                            let row_selected = if m == 0 {
                                                fit_mode == 0 && base_setup.scale == 100
                                            } else {
                                                fit_mode == m
                                            };
                                            if ui_kit::dialog_nav_row(
                                                ui,
                                                row_w,
                                                24.0,
                                                row_selected,
                                                lbl,
                                            )
                                            .clicked()
                                            {
                                                self.set_page(|p| match m {
                                                    1 => {
                                                        p.fit_to_page = true;
                                                        p.fit_width = 1;
                                                        p.fit_height = 1;
                                                    }
                                                    2 => {
                                                        p.fit_to_page = true;
                                                        p.fit_width = 1;
                                                        p.fit_height = 0;
                                                    }
                                                    3 => {
                                                        p.fit_to_page = true;
                                                        p.fit_width = 0;
                                                        p.fit_height = 1;
                                                    }
                                                    _ => {
                                                        p.fit_to_page = false;
                                                        p.fit_width = 0;
                                                        p.fit_height = 0;
                                                        p.scale = 100;
                                                    }
                                                });
                                            }
                                        }
                                        if fit_mode == 4 {
                                            let fw_s = if base_setup.fit_width == 0 {
                                                tr("自动", "Auto").to_string()
                                            } else {
                                                base_setup.fit_width.to_string()
                                            };
                                            let fh_s = if base_setup.fit_height == 0 {
                                                tr("自动", "Auto").to_string()
                                            } else {
                                                base_setup.fit_height.to_string()
                                            };
                                            let custom_lbl = if en {
                                                format!("Custom Fit ({fw_s} wide × {fh_s} tall)…")
                                            } else {
                                                format!("自定义适应（{fw_s} 页宽 × {fh_s} 页高）…")
                                            };
                                            if ui_kit::dialog_nav_row(
                                                ui,
                                                row_w,
                                                24.0,
                                                true,
                                                &custom_lbl,
                                            )
                                            .clicked()
                                            {
                                                do_page_setup_tab = Some(0);
                                            }
                                        }
                                        if fit_mode == 0 {
                                            ui.add_space(2.0);
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(tr("比例：", "Scale:"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                );
                                                let mut sc = base_setup.scale as f64;
                                                if ui_kit::spin(ui, &mut sc, 10.0, 400.0, 5.0, 62.0)
                                                {
                                                    self.set_page(|p| p.scale = sc as u16);
                                                }
                                                ui.label("%");
                                                if ui_kit::compact_button(
                                                    ui,
                                                    tr("自定义…", "Custom…"),
                                                )
                                                .clicked()
                                                {
                                                    do_page_setup_tab = Some(0);
                                                }
                                            });
                                        } else if fit_mode != 4 {
                                            ui.horizontal(|ui| {
                                                if ui_kit::compact_button(
                                                    ui,
                                                    tr("自定义页数缩放…", "Custom Scaling…"),
                                                )
                                                .clicked()
                                                {
                                                    do_page_setup_tab = Some(0);
                                                }
                                            });
                                        }
                                    });

                                    // 5. 打印元素与财务专业质量选项
                                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        ui_kit::dialog_section_title(
                                            ui,
                                            tr("打印元素与输出质量", "Sheet Elements & Quality"),
                                        );
                                        ui.horizontal(|ui| {
                                            let mut g = base_setup.gridlines;
                                            if ui
                                                .checkbox(&mut g, tr("网格线", "Gridlines"))
                                                .changed()
                                            {
                                                self.set_page(|p| p.gridlines = g);
                                            }
                                            let mut h = base_setup.headings;
                                            if ui
                                                .checkbox(
                                                    &mut h,
                                                    tr("行号列标", "Row & Col Headings"),
                                                )
                                                .changed()
                                            {
                                                self.set_page(|p| p.headings = h);
                                            }
                                        });
                                        ui.horizontal(|ui| {
                                            let mut ch = base_setup.center_h;
                                            if ui
                                                .checkbox(
                                                    &mut ch,
                                                    tr("水平居中", "Center Horizontally"),
                                                )
                                                .changed()
                                            {
                                                self.set_page(|p| p.center_h = ch);
                                            }
                                            let mut cv = base_setup.center_v;
                                            if ui
                                                .checkbox(
                                                    &mut cv,
                                                    tr("垂直居中", "Center Vertically"),
                                                )
                                                .changed()
                                            {
                                                self.set_page(|p| p.center_v = cv);
                                            }
                                        });
                                        ui.horizontal(|ui| {
                                            let mut bw = base_setup.black_and_white;
                                            if ui
                                                .checkbox(
                                                    &mut bw,
                                                    tr("黑白单色", "Black & White"),
                                                )
                                                .changed()
                                            {
                                                self.set_page(|p| p.black_and_white = bw);
                                            }
                                            let mut dr = base_setup.draft;
                                            if ui
                                                .checkbox(&mut dr, tr("草稿模式", "Draft Quality"))
                                                .changed()
                                            {
                                                self.set_page(|p| p.draft = dr);
                                            }
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("页序：", "Order:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            if let Some(over) = ui_kit::dialog_segmented_pills(
                                                ui,
                                                Some(base_setup.page_order_over_then_down),
                                                &[
                                                    (false, tr("先列后行", "Down, then over")),
                                                    (true, tr("先行后列", "Over, then down")),
                                                ],
                                            ) {
                                                self.set_page(move |p| {
                                                    p.page_order_over_then_down = over
                                                });
                                            }
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("批注：", "Comments:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let mut comments = base_setup.print_comments;
                                            let cmt_w = ui
                                                .available_width()
                                                .clamp(132.0, if en { 192.0_f32 } else { 164.0_f32 });
                                            if ui_kit::combo_box(
                                                ui,
                                                "studio_comments",
                                                &mut comments,
                                                &[
                                                    (0u8, tr("不打印", "None")),
                                                    (1, tr("工作表末尾汇总", "At end of sheet")),
                                                    (2, tr("如工作表所示", "As displayed on sheet")),
                                                ],
                                                cmt_w,
                                            ) {
                                                self.set_page(move |p| p.print_comments = comments);
                                            }
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("错误值：", "Errors:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let mut errors = base_setup.print_errors;
                                            let err_w = ui
                                                .available_width()
                                                .clamp(124.0, if en { 168.0_f32 } else { 148.0_f32 });
                                            if ui_kit::combo_box(
                                                ui,
                                                "studio_errors",
                                                &mut errors,
                                                &[
                                                    (0u8, tr("原样显示", "Displayed")),
                                                    (1, tr("空白", "<blank>")),
                                                    (2, "--"),
                                                    (3, "#N/A"),
                                                ],
                                                err_w,
                                            ) {
                                                self.set_page(move |p| p.print_errors = errors);
                                            }
                                        });
                                        // 区域与重复标题摘要 + 一键直达「工作表」页签
                                        let mut sheet_tags: Vec<String> = Vec::new();
                                        if let Some((r1, c1, r2, c2)) = base_setup.print_area {
                                            sheet_tags.push(format!(
                                                "{}{}:{}",
                                                tr("区域 ", "Area "),
                                                sheetcore::model::cell_name(r1, c1),
                                                sheetcore::model::cell_name(r2, c2)
                                            ));
                                            let count = base_setup.print_areas().len();
                                            if count > 1 {
                                                sheet_tags.push(format!("{} {}", tr("区域总数", "Areas"), count));
                                            }
                                        }
                                        if let Some((ra, rb)) = base_setup.title_rows {
                                            sheet_tags.push(format!(
                                                "{}${}:${}",
                                                tr("标题行 ", "Rows "),
                                                ra + 1,
                                                rb + 1
                                            ));
                                        }
                                        if let Some((ca, cb)) = base_setup.title_cols {
                                            sheet_tags.push(format!(
                                                "{}${}:${}",
                                                tr("标题列 ", "Cols "),
                                                sheetcore::model::col_label(ca),
                                                sheetcore::model::col_label(cb)
                                            ));
                                        }
                                        let title_summary = if sheet_tags.is_empty() {
                                            tr(
                                                "打印区域与重复标题：未设置",
                                                "Print area & repeat titles: None",
                                            )
                                            .to_string()
                                        } else {
                                            sheet_tags.join(" · ")
                                        };
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                egui::RichText::new(title_summary)
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            );
                                            if ui_kit::compact_button(
                                                ui,
                                                tr("设置…", "Configure…"),
                                            )
                                            .clicked()
                                            {
                                                do_page_setup_tab = Some(3);
                                            }
                                        });
                                    });

                                    // 6. 超越 Excel：原生矢量水印工作室
                                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        let wm_active = base_setup.watermark.is_active();
                                        let hdr = if wm_active {
                                            if en {
                                                format!(
                                                    "Watermark Studio ({})",
                                                    base_setup.watermark.text
                                                )
                                            } else {
                                                format!(
                                                    "水印工作室（{}）",
                                                    base_setup.watermark.text
                                                )
                                            }
                                        } else {
                                            tr("水印工作室（未启用）", "Watermark Studio (Off)")
                                                .into()
                                        };
                                        let wm_hdr_resp = ui_kit::dialog_nav_row(
                                            ui,
                                            ui.available_width(),
                                            26.0,
                                            self.print_studio.watermark_open,
                                            &hdr,
                                        );
                                        #[cfg(test)]
                                        {
                                            self.print_studio.last_wm_header_rect =
                                                Some((wm_hdr_resp.rect, ui.clip_rect()));
                                        }
                                        if wm_hdr_resp.clicked() {
                                            self.print_studio.watermark_open =
                                                !self.print_studio.watermark_open;
                                            if !self.print_studio.watermark_open {
                                                self.flush_watermark_draft();
                                            }
                                        }
                                        if self.print_studio.watermark_open {
                                            let mut wm = self
                                                .print_studio
                                                .watermark_draft
                                                .as_ref()
                                                .filter(|(key, _)| *key == draft_key)
                                                .map(|(_, d)| d.clone())
                                                .unwrap_or_else(|| base_setup.watermark.clone());
                                            let mut draft_changed = false;
                                            let mut commit_now = false;
                                            let mut any_live_edit = false;
                                            ui.horizontal_wrapped(|ui| {
                                                let presets: &[(&str, bool)] = if en {
                                                    &[
                                                        ("CONFIDENTIAL", false),
                                                        ("DRAFT", false),
                                                        ("INTERNAL", false),
                                                        ("REVIEWED", false),
                                                        ("Clear", true),
                                                    ]
                                                } else {
                                                    &[
                                                        ("机密", false),
                                                        ("草稿", false),
                                                        ("内部审阅", false),
                                                        ("已复核", false),
                                                        ("清除", true),
                                                    ]
                                                };
                                                for &(preset, is_clear) in presets {
                                                    if ui_kit::dialog_chip(
                                                        ui,
                                                        !is_clear && wm.text == preset,
                                                        preset,
                                                        false,
                                                        22.0,
                                                        "",
                                                    )
                                                    .clicked()
                                                    {
                                                        wm.text = if is_clear {
                                                            String::new()
                                                        } else {
                                                            preset.into()
                                                        };
                                                        draft_changed = true;
                                                        commit_now = true;
                                                    }
                                                }
                                            });
                                            let wm_input_w = ui.available_width().max(160.0);
                                            let wm_txt_resp = ui_kit::singleline_input(
                                                ui,
                                                &mut wm.text,
                                                wm_input_w,
                                                tr(
                                                    "输入自定义水印文字…",
                                                    "Enter custom watermark text…",
                                                ),
                                            );
                                            if wm_txt_resp.changed() {
                                                draft_changed = true;
                                            }
                                            if wm_txt_resp.has_focus() {
                                                any_live_edit = true;
                                            }
                                            if wm_txt_resp.lost_focus() && wm != base_setup.watermark {
                                                commit_now = true;
                                            }
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(tr("字号", "Size"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                );
                                                let sl = ui.add(
                                                    ui_kit::VectorSlider::new(
                                                        &mut wm.font_size,
                                                        20.0..=92.0,
                                                    )
                                                    .a11y_label(tr("字号", "Size")),
                                                );
                                                #[cfg(test)]
                                                {
                                                    self.print_studio.last_wm_size_slider_rect =
                                                        Some((sl.rect, ui.clip_rect()));
                                                }
                                                if sl.changed() {
                                                    draft_changed = true;
                                                    if !sl.dragged() && !sl.has_focus() {
                                                        commit_now = true;
                                                    }
                                                }
                                                if sl.dragged() || sl.has_focus() {
                                                    any_live_edit = true;
                                                }
                                                if ui_kit::slider_edit_finished(&sl) {
                                                    commit_now = true;
                                                }
                                            });
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(tr("角度", "Angle"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                );
                                                let sl = ui.add(
                                                    ui_kit::VectorSlider::new(
                                                        &mut wm.angle_deg,
                                                        -60.0..=60.0,
                                                    )
                                                    .a11y_label(tr("角度", "Angle"))
                                                    .suffix("°"),
                                                );
                                                if sl.changed() {
                                                    draft_changed = true;
                                                    if !sl.dragged() && !sl.has_focus() {
                                                        commit_now = true;
                                                    }
                                                }
                                                if sl.dragged() || sl.has_focus() {
                                                    any_live_edit = true;
                                                }
                                                if ui_kit::slider_edit_finished(&sl) {
                                                    commit_now = true;
                                                }
                                            });
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(tr("透明", "Opacity"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                );
                                                let mut pct = wm.opacity * 100.0;
                                                let sl = ui.add(
                                                    ui_kit::VectorSlider::new(&mut pct, 5.0..=55.0)
                                                        .a11y_label(tr("透明", "Opacity"))
                                                        .suffix("%"),
                                                );
                                                if sl.changed() {
                                                    wm.opacity = pct / 100.0;
                                                    draft_changed = true;
                                                    if !sl.dragged() && !sl.has_focus() {
                                                        commit_now = true;
                                                    }
                                                }
                                                if sl.dragged() || sl.has_focus() {
                                                    any_live_edit = true;
                                                }
                                                if ui_kit::slider_edit_finished(&sl) {
                                                    commit_now = true;
                                                }
                                            });
                                            ui.horizontal_wrapped(|ui| {
                                                if ui
                                                    .checkbox(
                                                        &mut wm.tiled,
                                                        tr("平铺满页", "Tile Across Page"),
                                                    )
                                                    .changed()
                                                {
                                                    draft_changed = true;
                                                    commit_now = true;
                                                }
                                                if let Some(c) = ui_kit::dialog_segmented_pills(
                                                    ui,
                                                    Some(wm.color),
                                                    &[
                                                        ([148u8, 163, 184], tr("灰", "Gray")),
                                                        ([220, 38, 38], tr("红", "Red")),
                                                        ([37, 99, 235], tr("蓝", "Blue")),
                                                    ],
                                                ) {
                                                    wm.color = c;
                                                    draft_changed = true;
                                                    commit_now = true;
                                                }
                                            });
                                            if commit_now {
                                                self.print_studio.watermark_draft = None;
                                                if wm != base_setup.watermark {
                                                    self.set_page(move |p| p.watermark = wm.clone());
                                                }
                                            } else if draft_changed
                                                || (any_live_edit
                                                    && self.print_studio.watermark_draft.is_some())
                                            {
                                                self.print_studio.watermark_draft =
                                                    Some((draft_key, wm));
                                            }
                                        }
                                    });

                                    // 7. 导出分辨率与高级页面设置
                                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        ui_kit::dialog_section_title(
                                            ui,
                                            tr("导出与高级设置", "Export & Advanced"),
                                        );
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr(
                                                    "PNG 分辨率：",
                                                    "PNG Resolution:",
                                                ))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                            );
                                            if let Some(dpi) = ui_kit::dialog_segmented_pills(
                                                ui,
                                                Some(self.print_studio.png_dpi),
                                                &[(150u32, "150 DPI"), (300u32, "300 DPI")],
                                            ) {
                                                self.print_studio.png_dpi = dpi;
                                            }
                                        });
                                        let has_hf = !base_setup.header.is_empty()
                                            || !base_setup.footer.is_empty()
                                            || (base_setup.different_first_page
                                                && (!base_setup.first_header.is_empty()
                                                    || !base_setup.first_footer.is_empty()))
                                            || (base_setup.different_odd_even
                                                && (!base_setup.even_header.is_empty()
                                                    || !base_setup.even_footer.is_empty()));
                                        let fpn_txt = match base_setup.first_page_number {
                                            Some(n) if en => format!("Start page #{n}"),
                                            Some(n) => format!("起始页码：第 {n} 页"),
                                            None if en => "Start page: Auto".to_string(),
                                            None => "起始页码：自动".to_string(),
                                        };
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{} · {fpn_txt}",
                                                if has_hf {
                                                    tr("页眉/页脚：已设置", "Header/Footer: Set")
                                                } else {
                                                    tr("页眉/页脚：无", "Header/Footer: None")
                                                }
                                            ))
                                            .size(11.0)
                                            .color(pal.text_weak),
                                        );
                                        ui.horizontal_wrapped(|ui| {
                                            if ui_kit::secondary_button(
                                                ui,
                                                tr("页眉/页脚设计…", "Header & Footer…"),
                                            )
                                            .clicked()
                                            {
                                                do_page_setup_tab = Some(2);
                                            }
                                            if ui_kit::secondary_button(
                                                ui,
                                                tr("完整页面设置…", "Page Setup…"),
                                            )
                                            .clicked()
                                            {
                                                do_page_setup_tab = Some(0);
                                            }
                                        });
                                    });
                                    ui_kit::scroll_to_focused_control(ui);
                                });
                            // 左侧设置区仍有下方内容时绘制底部轻柔渐隐提示，避免底卡看似生硬拦腰截断
                            if pal.theme != crate::theme::AppTheme::HighContrast
                                && ctrl_scroll.content_size.y > ctrl_scroll.inner_rect.height() + 6.0
                                && ctrl_scroll.state.offset.y + ctrl_scroll.inner_rect.height()
                                    < ctrl_scroll.content_size.y - 6.0
                            {
                                let r = ctrl_scroll.inner_rect;
                                let fade_r = Rect::from_min_max(
                                    egui::pos2(r.left(), (r.bottom() - 22.0).max(r.top())),
                                    egui::pos2((r.right() - 10.0).max(r.left()), r.bottom()),
                                );
                                let mut mesh = egui::Mesh::default();
                                let uv = egui::epaint::WHITE_UV;
                                mesh.vertices.extend_from_slice(&[
                                    egui::epaint::Vertex { pos: fade_r.left_top(), uv, color: Color32::TRANSPARENT },
                                    egui::epaint::Vertex { pos: fade_r.right_top(), uv, color: Color32::TRANSPARENT },
                                    egui::epaint::Vertex { pos: fade_r.right_bottom(), uv, color: pal.dialog_bg },
                                    egui::epaint::Vertex { pos: fade_r.left_bottom(), uv, color: pal.dialog_bg },
                                ]);
                                mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                                ui.painter().add(egui::Shape::mesh(mesh));
                            }
                        });
                    });

                    ui.separator();

                    // ==================== 右侧出版级实时纸张画布 ====================
                    let live_watermark_ops: Option<Vec<sheetcore::print::WatermarkOp>> = self
                        .print_studio
                        .watermark_draft
                        .as_ref()
                        .filter(|(key, _)| *key == draft_key)
                        .map(|(_, wm)| {
                            sheetcore::print::watermark_ops(wm, eff_setup.black_and_white, pw, ph)
                        })
                        .or_else(|| {
                            let live_wm = &self.wb.sheet(self.sheet_idx).page.watermark;
                            (live_wm != &eff_setup.watermark).then(|| {
                                sheetcore::print::watermark_ops(
                                    live_wm,
                                    eff_setup.black_and_white,
                                    pw,
                                    ph,
                                )
                            })
                        });
                    ui.vertical(|ui| {
                        let avail_w = ui.available_width().max(332.0);
                        ui.set_width(avail_w);

                        // 窄窗口将翻页和缩放移到第二行，保留向前、向后两个按钮。
                        let compact = avail_w < if en { 660.0 } else { 590.0 };
                        let (bar_rect, _) = ui.allocate_exact_size(
                            Vec2::new(avail_w, if compact { 60.0 } else { 28.0 }),
                            Sense::hover(),
                        );
                        let mut nav_rect = bar_rect;
                        nav_rect.set_top(bar_rect.bottom() - 28.0);
                        let mut right_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(nav_rect)
                                .layout(egui::Layout::right_to_left(egui::Align::Center)),
                        );
                        right_ui.spacing_mut().item_spacing.x = 5.0;
                        // 预留 96pt 滑杆、三位百分比和两侧间距。
                        nav_rect.set_right(bar_rect.right() - 160.0);
                        let left_rect = if compact {
                            Rect::from_min_size(bar_rect.min, Vec2::new(avail_w, 28.0))
                        } else {
                            nav_rect
                        };
                        let mut left_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(left_rect)
                                .layout(egui::Layout::left_to_right(egui::Align::Center)),
                        );
                        left_ui.set_clip_rect(left_rect.intersect(ui.clip_rect()));
                        left_ui.spacing_mut().item_spacing.x = 5.0;
                        // 缩略栏连同边距会占去约 130pt。窄屏临时收起，不改用户偏好。
                        let thumb_enabled = total > 1 && avail_w >= 430.0;
                        let thumb_resp = left_ui
                            .add_enabled_ui(thumb_enabled, |ui| {
                                ui_kit::dialog_chip(
                                    ui,
                                    thumb_enabled && self.print_studio.show_thumbnails,
                                    tr("缩略图", "Thumbnails"),
                                    false,
                                    24.0,
                                    "",
                                )
                            })
                            .inner;
                        if thumb_enabled && thumb_resp.clicked() {
                            self.print_studio.show_thumbnails = !self.print_studio.show_thumbnails;
                        }
                        if total == 1 {
                            thumb_resp.on_disabled_hover_text(tr("仅 1 页", "Only 1 page"));
                        } else if !thumb_enabled {
                            thumb_resp.on_disabled_hover_text(tr(
                                "加宽窗口以显示缩略图",
                                "Widen the window to show thumbnails",
                            ));
                        } else {
                            thumb_resp.on_hover_text(tr(
                                "显示/隐藏左侧页面缩略图",
                                "Show/hide page thumbnails sidebar",
                            ));
                        }
                        if let Some(facing) = ui_kit::dialog_segmented_pills(
                            &mut left_ui,
                            Some(self.print_studio.facing_pages),
                            &[
                                (false, tr("单页", "Single")),
                                (true, tr("双页", "Facing")),
                            ],
                        ) {
                            self.print_studio.facing_pages = facing;
                        }
                        if ui_kit::dialog_chip(
                            &mut left_ui,
                            self.print_studio.show_margin_guides,
                            tr("拖拽边距", "Show Margins"),
                            false,
                            24.0,
                            "",
                        )
                        .clicked()
                        {
                            self.print_studio.show_margin_guides =
                                !self.print_studio.show_margin_guides;
                        }
                        if compact {
                            left_ui = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(nav_rect)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            left_ui.set_clip_rect(nav_rect.intersect(ui.clip_rect()));
                            left_ui.spacing_mut().item_spacing.x = 5.0;
                        } else {
                            left_ui.separator();
                        }
                        if ui_kit::nav_button(
                            &mut left_ui, None,
                            true,
                            page_no > 0,
                            tr("上一页", "Previous page"),
                        )
                        .clicked()
                            && page_no > 0
                        {
                            let step = if self.print_studio.facing_pages { 2 } else { 1 };
                            goto_page = Some(page_no.saturating_sub(step));
                        }
                        left_ui.label(if en {
                            format!("Page {} / {}", page_no + 1, total)
                        } else {
                            format!("第 {} / {} 页", page_no + 1, total)
                        });
                        let next_page = ui_kit::nav_button(
                            &mut left_ui, None,
                            false,
                            page_no + 1 < total,
                            tr("下一页", "Next page"),
                        );
                        #[cfg(test)]
                        ctx.data_mut(|d| d.insert_temp(
                            egui::Id::new("studio_nav_test_bounds"),
                            (next_page.rect, left_ui.clip_rect(), bar_rect),
                        ));
                        if next_page.clicked() && page_no + 1 < total {
                            let step = if self.print_studio.facing_pages { 2 } else { 1 };
                            goto_page = Some((page_no + step).min(total - 1));
                        }
                        if left_ui.available_width() > 36.0 {
                            left_ui.separator();
                            let full_paper = eff_setup.paper_label();
                            let short_paper = full_paper.split(" (").next().unwrap_or(full_paper);
                            let badge = if left_ui.available_width() >= 180.0 {
                                if en {
                                    format!("{full_paper} · Scale {:.0}%", page_scale * 100.0)
                                } else {
                                    format!("{full_paper} · 缩放 {:.0}%", page_scale * 100.0)
                                }
                            } else if en {
                                format!("{short_paper} · Scale {:.0}%", page_scale * 100.0)
                            } else {
                                format!("{short_paper} · 缩放 {:.0}%", page_scale * 100.0)
                            };
                            left_ui
                                .add(
                                    egui::Label::new(
                                        egui::RichText::new(badge).size(12.0).weak(),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(if en {
                                    format!("{full_paper} · Print Scale {:.0}%", page_scale * 100.0)
                                } else {
                                    format!("{full_paper} · 打印缩放 {:.0}%", page_scale * 100.0)
                                });
                        }
                        ui.add_space(4.0);

                        let canvas_h = (panel_top + body_h - ui.cursor().top() - 4.0).max(112.0);
                        let thumb_inner_h = canvas_h - 14.0;
                        let desk_inner_h = canvas_h - 30.0;
                        ui.horizontal_top(|ui| {
                            // 可选左侧缩略图导航栏（严格纵向虚拟化堆叠，圆角卡片 + 激活态 accent 高亮环）
                            if self.print_studio.show_thumbnails && thumb_enabled {
                                egui::Frame::NONE
                                    .fill(pal.surface_subtle())
                                    .stroke(Stroke::new(1.0f32, pal.card_border))
                                    .corner_radius(6.0)
                                    .inner_margin(egui::Margin::same(6))
                                    .show(ui, |ui| {
                                        ui.vertical(|ui| {
                                            ui.set_width(104.0);
                                            ui.set_min_height(thumb_inner_h);
                                            ui.set_max_height(thumb_inner_h);
                                            let th_w = 72.0;
                                            let th_h = (th_w * ph / pw.max(1.0)).clamp(44.0, 114.0);
                                            let card_h = th_h + 28.0;
                                            let th_shadow = thumbnail_paper_shadow(pal);
                                            ui.scope(|ui| {
                                                let orig_widgets = ui.visuals().widgets.clone();
                                                ui_kit::style_list_scrollbar(ui);
                                                ui.spacing_mut().item_spacing.y = 6.0;
                                                egui::ScrollArea::vertical()
                                                    .id_salt("studio_thumbs")
                                                    .max_height(thumb_inner_h)
                                                    .auto_shrink([false, false])
                                                    .show_rows(ui, card_h, total, |ui, range| {
                                                        ui.visuals_mut().widgets = orig_widgets;
                                                        let strip_w = ui
                                                            .available_width()
                                                            .max(th_w + 14.0);
                                                        for ti in range {
                                                            let active = ti == page_no
                                                                || (self.print_studio.facing_pages
                                                                    && ti == page_no + 1);
                                                            let page_lbl = if en {
                                                                format!("Page {}", ti + 1)
                                                            } else {
                                                                format!("第 {} 页", ti + 1)
                                                            };
                                                            let (card_rect, card_resp) = ui
                                                                .allocate_exact_size(
                                                                    Vec2::new(strip_w, card_h),
                                                                    Sense::click(),
                                                                );
                                                            if card_resp.hovered() {
                                                                ctx.set_cursor_icon(
                                                                    egui::CursorIcon::PointingHand,
                                                                );
                                                            }
                                                            let hov_t = ui_kit::anim_hover(
                                                                ctx,
                                                                card_resp.id.with("thumb_hov"),
                                                                !active && card_resp.hovered(),
                                                            );
                                                            let card_fill = if active {
                                                                pal.accent_tint
                                                            } else {
                                                                ui_kit::lerp_color(
                                                                    pal.card_bg,
                                                                    pal.hover,
                                                                    hov_t,
                                                                )
                                                            };
                                                            let card_stroke = if active {
                                                                Stroke::new(2.0f32, pal.accent)
                                                            } else if card_resp.hovered() {
                                                                Stroke::new(
                                                                    1.2f32,
                                                                    pal.accent_border(),
                                                                )
                                                            } else {
                                                                Stroke::new(1.0f32, pal.card_border)
                                                            };
                                                            let p = ui.painter();
                                                            p.rect(
                                                                card_rect,
                                                                6.0,
                                                                card_fill,
                                                                card_stroke,
                                                                egui::StrokeKind::Inside,
                                                            );

                                                            let paper_rect = Rect::from_min_size(
                                                                Pos2::new(
                                                                    card_rect.center().x
                                                                        - th_w * 0.5,
                                                                    card_rect.top() + 6.0,
                                                                ),
                                                                Vec2::new(th_w, th_h),
                                                            );
                                                            if th_shadow != egui::epaint::Shadow::NONE
                                                            {
                                                                p.add(th_shadow.as_shape(
                                                                    paper_rect,
                                                                    egui::CornerRadius::same(2),
                                                                ));
                                                            }
                                                            p.rect_filled(
                                                                paper_rect,
                                                                2.0,
                                                                Color32::WHITE,
                                                            );
                                                            let ops_arc = if ti == page_no {
                                                                ops_cur.clone()
                                                            } else {
                                                                self.cached_preview_page_ops(
                                                                    &layout, ti,
                                                                )
                                                            };
                                                            paint_out_on_egui(
                                                                ctx,
                                                                p,
                                                                paper_rect,
                                                                ph,
                                                                ops_arc.as_ref(),
                                                                &mut self
                                                                    .print_studio
                                                                    .preview_textures,
                                                                true,
                                                                live_watermark_ops.as_deref(),
                                                            );
                                                            p.rect_stroke(
                                                                paper_rect,
                                                                2.0,
                                                                Stroke::new(
                                                                    if active { 1.25f32 } else { 1.0f32 },
                                                                    if active {
                                                                        pal.accent
                                                                    } else {
                                                                        pal.card_border
                                                                    },
                                                                ),
                                                                egui::StrokeKind::Inside,
                                                            );

                                                            let lbl_font = if active {
                                                                ui_kit::medium_in(ctx, 11.0)
                                                            } else {
                                                                FontId::proportional(11.0)
                                                            };
                                                            let lbl_col = if active {
                                                                pal.accent
                                                            } else {
                                                                pal.text_weak
                                                            };
                                                            p.text(
                                                                Pos2::new(
                                                                    card_rect.center().x,
                                                                    (paper_rect.bottom()
                                                                        + card_rect.bottom())
                                                                        * 0.5,
                                                                ),
                                                                Align2::CENTER_CENTER,
                                                                &page_lbl,
                                                                lbl_font,
                                                                lbl_col,
                                                            );
                                                            ui_kit::focus_ring(
                                                                ui, &card_resp, card_rect, 6.0,
                                                            );
                                                            ui_kit::a11y_name(
                                                                &card_resp,
                                                                &page_lbl,
                                                                true,
                                                                Some(active),
                                                            );
                                                            if card_resp.clicked() {
                                                                goto_page = Some(ti);
                                                            }
                                                        }
                                                    });
                                            });
                                        });
                                    });
                                ui.add_space(4.0);
                            }

                            // 主纸张预览台（单页或双页对开，真实弥散阴影纸张 + 自动水平居中）
                            egui::Frame::NONE
                                .fill(studio_desk_bg(pal))
                                .stroke(Stroke::new(1.0f32, pal.card_border))
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::same(14))
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                        let desk_inner_w = ui.available_width().max(1.0);
                                        let desk_size = Vec2::new(desk_inner_w, desk_inner_h);
                                        ui.set_min_size(desk_size);
                                        ui.set_max_height(desk_inner_h);
                                        let base_h = if ops_next.is_some() { 410.0 } else { 510.0 };
                                        let paper = Vec2::new(base_h * pw / ph.max(1.0), base_h);
                                        let zoom = self.print_studio.preview_zoom_controls(
                                            &mut right_ui,
                                            &mut self.dialogs.page_setup.preview_zoom,
                                            desk_size,
                                            paper,
                                            ops_next.is_some(),
                                        );
                                        ui.scope(|ui| {
                                            let orig_widgets = ui.visuals().widgets.clone();
                                            ui_kit::style_list_scrollbar(ui);
                                            let _desk = egui::ScrollArea::both()
                                                .id_salt("studio_paper_desk")
                                                .max_width(desk_inner_w)
                                                .max_height(desk_inner_h)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    ui.visuals_mut().widgets = orig_widgets;
                                                    // 纸张之间和四周均显式留白，避免额外的控件间距撑出滚动条。
                                                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                                                    let page_h = paper.y * zoom;
                                                    let page_w = paper.x * zoom;
                                                    let show_guides =
                                                        self.print_studio.show_margin_guides;
                                                    let content_w = if ops_next.is_some() {
                                                        page_w * 2.0 + 16.0
                                                    } else {
                                                        page_w
                                                    };
                                                    let min_pad = 10.0;
                                                    let left_pad = ((desk_inner_w
                                                        - content_w
                                                        - 10.0)
                                                        * 0.5)
                                                        .max(min_pad);
                                                    let top_pad = ((desk_inner_h - page_h - 10.0)
                                                        * 0.5)
                                                        .max(min_pad);
                                                    if top_pad > 0.5 {
                                                        ui.add_space(top_pad);
                                                    }

                                                    ui.horizontal_top(|ui| {
                                                        if left_pad > 0.5 {
                                                            ui.add_space(left_pad);
                                                        }
                                                        // 第 1 张纸（带真实弥散投影与可拖拽页边距标尺线）
                                                        let (resp, painter) = ui.allocate_painter(
                                                            Vec2::new(page_w, page_h),
                                                            Sense::hover(),
                                                        );
                                                        let pr = resp.rect;
                                                        #[cfg(test)]
                                                        {
                                                            self.print_studio.last_paper_rect =
                                                                Some(pr);
                                                        }
                                                        paint_preview_paper_sheet(
                                                            ctx,
                                                            ui.painter(),
                                                            &painter,
                                                            pr,
                                                            ph,
                                                            &ops_cur,
                                                            &mut self.print_studio.preview_textures,
                                                            pal,
                                                            live_watermark_ops.as_deref(),
                                                        );

                                                        let mut active_margins = margins;
                                                        if let Some((key, dm)) =
                                                            self.print_studio.drag_margins
                                                            && key == draft_key
                                                        {
                                                            active_margins[0..4]
                                                                .copy_from_slice(&dm);
                                                        }

                                                        // 纸面直接拖拽 4 条页边距参考线（左/右/上/下；拖拽中仅更新本地草稿，松手提交一次 `set_page`）
                                                        if show_guides {
                                                            let s_pt = page_h / ph.max(1.0);
                                                            let lx = pr.min.x
                                                                + active_margins[0] * 72.0 * s_pt;
                                                            let rx = pr.max.x
                                                                - active_margins[1] * 72.0 * s_pt;
                                                            let ty = pr.min.y
                                                                + active_margins[2] * 72.0 * s_pt;
                                                            let by = pr.max.y
                                                                - active_margins[3] * 72.0 * s_pt;
                                                            let handles = [
                                                                (
                                                                    0usize,
                                                                    Rect::from_min_max(
                                                                        Pos2::new(
                                                                            lx - 4.0,
                                                                            pr.min.y,
                                                                        ),
                                                                        Pos2::new(
                                                                            lx + 4.0,
                                                                            pr.max.y,
                                                                        ),
                                                                    ),
                                                                    true,
                                                                    tr("左边距", "Left Margin"),
                                                                ),
                                                                (
                                                                    1usize,
                                                                    Rect::from_min_max(
                                                                        Pos2::new(
                                                                            rx - 4.0,
                                                                            pr.min.y,
                                                                        ),
                                                                        Pos2::new(
                                                                            rx + 4.0,
                                                                            pr.max.y,
                                                                        ),
                                                                    ),
                                                                    true,
                                                                    tr("右边距", "Right Margin"),
                                                                ),
                                                                (
                                                                    2usize,
                                                                    Rect::from_min_max(
                                                                        Pos2::new(
                                                                            pr.min.x,
                                                                            ty - 4.0,
                                                                        ),
                                                                        Pos2::new(
                                                                            pr.max.x,
                                                                            ty + 4.0,
                                                                        ),
                                                                    ),
                                                                    false,
                                                                    tr("上边距", "Top Margin"),
                                                                ),
                                                                (
                                                                    3usize,
                                                                    Rect::from_min_max(
                                                                        Pos2::new(
                                                                            pr.min.x,
                                                                            by - 4.0,
                                                                        ),
                                                                        Pos2::new(
                                                                            pr.max.x,
                                                                            by + 4.0,
                                                                        ),
                                                                    ),
                                                                    false,
                                                                    tr("下边距", "Bottom Margin"),
                                                                ),
                                                            ];
                                                            let pw_in = pw / 72.0;
                                                            let ph_in = ph / 72.0;
                                                            let margin_inches_at =
                                                                |idx: usize, pos: Pos2, cur: [f32; 6]| -> f32 {
                                                                    match idx {
                                                                        0 => {
                                                                            let max_l = (pw_in - cur[1] - 1.0)
                                                                                .clamp(0.0, 4.0);
                                                                            ((pos.x - pr.min.x)
                                                                                / (72.0 * s_pt))
                                                                                .clamp(0.0, max_l)
                                                                        }
                                                                        1 => {
                                                                            let max_r = (pw_in - cur[0] - 1.0)
                                                                                .clamp(0.0, 4.0);
                                                                            ((pr.max.x - pos.x)
                                                                                / (72.0 * s_pt))
                                                                                .clamp(0.0, max_r)
                                                                        }
                                                                        2 => {
                                                                            let max_t = (ph_in - cur[3] - 1.0)
                                                                                .clamp(0.0, 4.0);
                                                                            ((pos.y - pr.min.y)
                                                                                / (72.0 * s_pt))
                                                                                .clamp(0.0, max_t)
                                                                        }
                                                                        _ => {
                                                                            let max_b = (ph_in - cur[2] - 1.0)
                                                                                .clamp(0.0, 4.0);
                                                                            ((pr.max.y - pos.y)
                                                                                / (72.0 * s_pt))
                                                                                .clamp(0.0, max_b)
                                                                        }
                                                                    }
                                                                };
                                                            let mut drag_readout: Option<(Pos2, &str, f32)> = None;
                                                            for (idx, hrect, horiz, label) in
                                                                handles
                                                            {
                                                                let hr = ui.interact(
                                                                    hrect,
                                                                    egui::Id::new((
                                                                        "studio_margin_drag",
                                                                        idx,
                                                                    )),
                                                                    Sense::drag(),
                                                                );
                                                                if hr.hovered() || hr.dragged() {
                                                                    ctx.set_cursor_icon(if horiz {
                                                                        egui::CursorIcon::ResizeHorizontal
                                                                    } else {
                                                                        egui::CursorIcon::ResizeVertical
                                                                    });
                                                                }
                                                                if hr.dragged()
                                                                    && let Some(pos) =
                                                                        hr.interact_pointer_pos()
                                                                {
                                                                    let inches = margin_inches_at(
                                                                        idx,
                                                                        pos,
                                                                        active_margins,
                                                                    );
                                                                    active_margins[idx] = inches;
                                                                    self.print_studio.drag_margins =
                                                                        Some((
                                                                            draft_key,
                                                                            [
                                                                                active_margins[0],
                                                                                active_margins[1],
                                                                                active_margins[2],
                                                                                active_margins[3],
                                                                            ],
                                                                        ));
                                                                    drag_readout =
                                                                        Some((pos, label, inches));
                                                                }
                                                                if hr.drag_stopped() {
                                                                    let mut dm = self
                                                                        .print_studio
                                                                        .drag_margins
                                                                        .take()
                                                                        .filter(|(key, _)| {
                                                                            *key == draft_key
                                                                        })
                                                                        .map(|(_, d)| d)
                                                                        .unwrap_or([
                                                                            active_margins[0],
                                                                            active_margins[1],
                                                                            active_margins[2],
                                                                            active_margins[3],
                                                                        ]);
                                                                    if let Some(pos) =
                                                                        hr.interact_pointer_pos()
                                                                    {
                                                                        let mut cur = active_margins;
                                                                        cur[0..4].copy_from_slice(&dm);
                                                                        dm[idx] = margin_inches_at(
                                                                            idx, pos, cur,
                                                                        );
                                                                    }
                                                                    active_margins[0..4]
                                                                        .copy_from_slice(&dm);
                                                                    margin_commit = Some(dm);
                                                                }
                                                            }
                                                            paint_margin_guide_lines(
                                                                &painter,
                                                                pr,
                                                                ph,
                                                                active_margins,
                                                                show_hf_guides,
                                                            );
                                                            if let Some((pos, label, inches)) =
                                                                drag_readout
                                                            {
                                                                let readout = format!(
                                                                    "{label}: {:.1} mm",
                                                                    inches * 25.4
                                                                );
                                                                let galley = painter.layout_no_wrap(
                                                                    readout,
                                                                    ui_kit::medium_in(ctx, 12.0),
                                                                    pal.text,
                                                                );
                                                                let pill_sz = galley.size()
                                                                    + Vec2::new(12.0, 6.0);
                                                                let pill_min = Pos2::new(
                                                                    (pos.x + 10.0).clamp(
                                                                        pr.min.x + 4.0,
                                                                        (pr.max.x
                                                                            - pill_sz.x
                                                                            - 4.0)
                                                                            .max(pr.min.x + 4.0),
                                                                    ),
                                                                    (pos.y - pill_sz.y - 8.0)
                                                                        .clamp(
                                                                            pr.min.y + 4.0,
                                                                            (pr.max.y
                                                                                - pill_sz.y
                                                                                - 4.0)
                                                                                .max(
                                                                                    pr.min.y + 4.0,
                                                                                ),
                                                                        ),
                                                                );
                                                                let pill_rect = Rect::from_min_size(
                                                                    pill_min, pill_sz,
                                                                );
                                                                painter.rect(
                                                                    pill_rect,
                                                                    4.0,
                                                                    pal.dialog_bg,
                                                                    Stroke::new(
                                                                        1.25f32, pal.accent,
                                                                    ),
                                                                    egui::StrokeKind::Inside,
                                                                );
                                                                let tpos = Align2::CENTER_CENTER
                                                                    .anchor_size(
                                                                        pill_rect.center(),
                                                                        galley.size(),
                                                                    )
                                                                    .min;
                                                                painter.galley(
                                                                    tpos, galley, pal.text,
                                                                );
                                                            }
                                                        }

                                                        // 双页对开：第 2 张纸（同步绘制弥散阴影与页边距参考线）
                                                        if let Some((_nidx, ref next_ops)) =
                                                            ops_next
                                                        {
                                                            ui.add_space(16.0);
                                                            let (r2, p2) = ui.allocate_painter(
                                                                Vec2::new(page_w, page_h),
                                                                Sense::hover(),
                                                            );
                                                            let pr2 = r2.rect;
                                                            paint_preview_paper_sheet(
                                                                ctx,
                                                                ui.painter(),
                                                                &p2,
                                                                pr2,
                                                                ph,
                                                                next_ops,
                                                                &mut self
                                                                    .print_studio
                                                                    .preview_textures,
                                                                pal,
                                                                live_watermark_ops.as_deref(),
                                                            );
                                                            if show_guides {
                                                                paint_margin_guide_lines(
                                                                    &p2,
                                                                    pr2,
                                                                    ph,
                                                                    active_margins,
                                                                    show_hf_guides,
                                                                );
                                                            }
                                                        }
                                                        ui.add_space(min_pad);
                                                    });
                                                    ui.add_space(min_pad + 4.0);
                                                });
                                            #[cfg(test)]
                                            ctx.data_mut(|d| d.insert_temp(
                                                egui::Id::new("studio_desk_test_bounds"),
                                                (_desk.inner_rect, _desk.content_size),
                                            ));
                                        });
                                    });
                                });
                        });
                    });
                });
                if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                    open = false;
                }
            });

        if let Some(dm) = margin_commit
            && (0..4).any(|i| (dm[i] - margins[i]).abs() > 1e-4)
        {
            self.set_page(move |p| {
                p.margins[0] = dm[0];
                p.margins[1] = dm[1];
                p.margins[2] = dm[2];
                p.margins[3] = dm[3];
            });
        }
        let no_popup_or_menu =
            !ctx.memory(|m| m.any_popup_open()) && !ui_kit::any_text_edit_context_menu_open(ctx);
        if !child_modal_open && no_popup_or_menu {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.print_studio.drag_margins = None;
                open = false;
            } else if !ctx.wants_keyboard_input() && total > 1 {
                let step = if self.print_studio.facing_pages { 2 } else { 1 };
                ctx.input(|i| {
                    if i.key_pressed(Key::PageDown) || i.key_pressed(Key::ArrowRight) {
                        goto_page = Some((page_no + step).min(total - 1));
                    } else if i.key_pressed(Key::PageUp) || i.key_pressed(Key::ArrowLeft) {
                        goto_page = Some(page_no.saturating_sub(step));
                    } else if i.key_pressed(Key::Home) {
                        goto_page = Some(0);
                    } else if i.key_pressed(Key::End) {
                        goto_page = Some(total - 1);
                    }
                });
            }
        }
        if let Some(p) = goto_page {
            self.dialogs.page_setup.preview_page = p;
        }
        if do_refresh_printers {
            self.dialogs.page_setup.page_setup_printers.clear();
            self.refresh_printers();
        }
        if do_print
            || do_system_print
            || do_export_pdf
            || do_export_png
            || do_open_image_export
            || do_page_setup_tab.is_some()
            || !open
        {
            self.flush_watermark_draft();
        }
        if do_system_print {
            self.system_print();
        }
        if do_print {
            self.print_to_printer_native();
        }
        if do_export_pdf {
            self.export_pdf_from_studio_dialog();
        }
        if do_export_png {
            self.export_current_page_png_dialog();
        }
        if do_open_image_export {
            let init_mode = match self.print_studio.scope {
                2 => crate::image_export::ImageExportMode::SelectionImage,
                1 => crate::image_export::ImageExportMode::BatchPages,
                _ => crate::image_export::ImageExportMode::SheetLongImage,
            };
            self.open_image_export_dialog(Some(init_mode));
        }
        if let Some(tab) = do_page_setup_tab {
            ctx.data_mut(|d| d.insert_temp(egui::Id::new("page_setup_active_tab"), tab));
            self.open_page_setup();
        }
        self.finish_print_studio_frame(ctx, open);
    }

    fn finish_print_studio_frame(&mut self, ctx: &egui::Context, open: bool) {
        if !open {
            if self.print_studio.dialog_prep.take().is_some() {
                self.status = crate::i18n::pick("已取消打印准备", "Print setup cancelled").into();
            }
            self.print_studio.drag_margins = None;
            self.print_studio.preview_textures.clear();
        }
        self.dialogs.page_setup.print_preview = open;
        self.poll_and_draw_image_export(ctx);
    }

    /// 可视化三区页眉与页脚设计器（左 / 中 / 右独立输入 + 一键令牌芯片 + 首页/奇偶页差异 + 实时预览）
    pub(crate) fn draw_modern_header_footer_dialog(&mut self, ctx: &egui::Context) {
        if !self.dialogs.page_setup.hf_dlg {
            self.print_studio.hf_draft = None;
            return;
        }
        let draft_key = self.print_studio_draft_key();
        let need_init = self
            .print_studio
            .hf_draft
            .as_ref()
            .is_none_or(|d| !d.matches_key(draft_key));
        if need_init {
            let p = &self.wb.sheet(self.sheet_idx).page;
            self.print_studio.hf_draft = Some(Box::new(HfDraft {
                doc_uid: draft_key.0,
                wb_epoch: draft_key.1,
                sheet_id: draft_key.2,
                tab: 0,
                active_zone: 1,
                different_first: p.different_first_page,
                different_odd_even: p.different_odd_even,
                header: split_hf_zones(&p.header),
                footer: split_hf_zones(&p.footer),
                first_header: split_hf_zones(&p.first_header),
                first_footer: split_hf_zones(&p.first_footer),
                even_header: split_hf_zones(&p.even_header),
                even_footer: split_hf_zones(&p.even_footer),
                opened: [
                    p.header.clone(), p.footer.clone(),
                    p.first_header.clone(), p.first_footer.clone(),
                    p.even_header.clone(), p.even_footer.clone(),
                ],
                opened_flags: (p.different_first_page, p.different_odd_even),
                conflict: false,
            }));
        }
        let hctx = make_header_ctx(&self.wb, self.sheet_idx);
        let mut draft = self.print_studio.hf_draft.take().unwrap();
        let mut open = true;
        let mut ok = false;
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;

        ui_kit::window(
            ctx,
            tr("页眉和页脚设计器", "Header & Footer"),
            660.0,
        )
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let pal = crate::theme::palette();
                ui.spacing_mut().item_spacing = Vec2::splat(6.0);

                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(
                            &mut draft.different_first,
                            tr("首页不同", "Different First Page"),
                        );
                        ui.checkbox(
                            &mut draft.different_odd_even,
                            tr("奇偶页不同", "Different Odd & Even"),
                        );
                        ui.separator();
                        if !draft.different_first && draft.tab == 1 {
                            draft.tab = 0;
                        }
                        if !draft.different_odd_even && draft.tab == 2 {
                            draft.tab = 0;
                        }
                        let mut tabs: Vec<(u8, &str)> = Vec::with_capacity(3);
                        tabs.push((0, tr("常规页", "Regular")));
                        if draft.different_first {
                            tabs.push((1, tr("首页", "First Page")));
                        }
                        if draft.different_odd_even {
                            tabs.push((2, tr("偶数页", "Even Pages")));
                        }
                        if let Some(tab) = ui_kit::dialog_segmented_pills(ui, Some(draft.tab), &tabs)
                        {
                            draft.tab = tab;
                        }
                    });

                    // 一键快捷预设（作用于当前选中页签：常规页 / 首页 / 偶数页）
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(tr("快捷预设：", "Presets:"))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                        let (h, f) = match draft.tab {
                            1 => (&mut draft.first_header, &mut draft.first_footer),
                            2 => (&mut draft.even_header, &mut draft.even_footer),
                            _ => (&mut draft.header, &mut draft.footer),
                        };
                        if ui_kit::compact_button(
                            ui,
                            tr("标准页码（第 1 页 / 共 N 页）", "Page 1 of N"),
                        )
                        .clicked()
                        {
                            *f = [
                                String::new(),
                                tr("第 &P 页 / 共 &N 页", "Page &P of &N").into(),
                                String::new(),
                            ];
                        }
                        if ui_kit::compact_button(ui, tr("标准归档预设", "Standard Archive"))
                            .clicked()
                        {
                            *h = [
                                "&F".into(),
                                "&A".into(),
                                tr("制表日期：&D", "Date: &D").into(),
                            ];
                            *f = [
                                tr("内部资料", "Internal Use").into(),
                                tr("第 &P 页，共 &N 页", "Page &P of &N").into(),
                                "&T".into(),
                            ];
                        }
                        if ui_kit::compact_button(ui, tr("全部清空", "Clear All"))
                            .on_hover_text(tr(
                                "清空当前页签的页眉与页脚",
                                "Clear header and footer for the current tab",
                            ))
                            .clicked()
                        {
                            *h = Default::default();
                            *f = Default::default();
                        }
                    });

                    // 令牌插入芯片栏
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(tr("插入动态字段：", "Insert Field:"))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                        for (lbl, tok) in [
                            (tr("页码 &P", "Page &P"), "&P"),
                            (tr("总页数 &N", "Pages &N"), "&N"),
                            (tr("日期 &D", "Date &D"), "&D"),
                            (tr("时间 &T", "Time &T"), "&T"),
                            (tr("文件名 &F", "File &F"), "&F"),
                            (tr("工作表 &A", "Sheet &A"), "&A"),
                            (tr("路径 &Z", "Path &Z"), "&Z"),
                        ] {
                            if ui_kit::dialog_chip(ui, false, lbl, false, 22.0, "").clicked() {
                                let (h, f) = match draft.tab {
                                    1 => (&mut draft.first_header, &mut draft.first_footer),
                                    2 => (&mut draft.even_header, &mut draft.even_footer),
                                    _ => (&mut draft.header, &mut draft.footer),
                                };
                                match draft.active_zone {
                                    0..=2 => h[draft.active_zone as usize].push_str(tok),
                                    3..=5 => f[(draft.active_zone - 3) as usize].push_str(tok),
                                    _ => h[1].push_str(tok),
                                }
                            }
                        }
                    });
                });

                let (hdr, ftr) = match draft.tab {
                    1 => (&mut draft.first_header, &mut draft.first_footer),
                    2 => (&mut draft.even_header, &mut draft.even_footer),
                    _ => (&mut draft.header, &mut draft.footer),
                };

                let zone_titles = [
                    tr("左区", "Left section"),
                    tr("中区", "Center section"),
                    tr("右区", "Right section"),
                ];
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    ui_kit::dialog_section_title(
                        ui,
                        tr("页眉（左 / 中 / 右）", "Header (Left / Center / Right)"),
                    );
                    ui.columns(3, |cols| {
                        for (i, title) in zone_titles.iter().enumerate() {
                            cols[i].label(
                                egui::RichText::new(*title)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let r = ui_kit::singleline_input(
                                &mut cols[i],
                                &mut hdr[i],
                                f32::INFINITY,
                                *title,
                            );
                            if r.gained_focus() || r.has_focus() {
                                draft.active_zone = i as u8;
                            }
                        }
                    });
                });

                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    ui_kit::dialog_section_title(
                        ui,
                        tr("页脚（左 / 中 / 右）", "Footer (Left / Center / Right)"),
                    );
                    ui.columns(3, |cols| {
                        for (i, title) in zone_titles.iter().enumerate() {
                            cols[i].label(
                                egui::RichText::new(*title)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let r = ui_kit::singleline_input(
                                &mut cols[i],
                                &mut ftr[i],
                                f32::INFINITY,
                                *title,
                            );
                            if r.gained_focus() || r.has_focus() {
                                draft.active_zone = (3 + i) as u8;
                            }
                        }
                    });
                });

                // 实时效果预览条
                let sim_page = if draft.tab == 2 { 2 } else { 1 };
                let raw_h = compose_hf_zones(hdr);
                let raw_f = compose_hf_zones(ftr);
                let (hl, hc, hr) = header_parts_with_ctx(&raw_h, sim_page, 5, Some(&hctx));
                let (fl, fc, fr) = header_parts_with_ctx(&raw_f, sim_page, 5, Some(&hctx));
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(if en {
                            format!("Live Preview (Sample Page {sim_page} of 5)")
                        } else {
                            format!("实时效果预览（模拟第 {sim_page} / 5 页）")
                        })
                        .size(11.0)
                        .weak(),
                    );
                    let row_w = ui.available_width();
                    ui.allocate_ui(egui::vec2(row_w, 22.0_f32), |ui| {
                        ui.columns(3, |c| {
                            c[0].label(egui::RichText::new(&hl).size(12.0));
                            c[1].vertical_centered(|u| {
                                u.label(egui::RichText::new(&hc).size(12.0));
                            });
                            c[2].with_layout(egui::Layout::right_to_left(egui::Align::Center), |u| {
                                u.label(egui::RichText::new(&hr).size(12.0));
                            });
                        });
                    });
                    ui.separator();
                    ui.allocate_ui(egui::vec2(row_w, 22.0_f32), |ui| {
                        ui.columns(3, |c| {
                            c[0].label(egui::RichText::new(&fl).size(12.0));
                            c[1].vertical_centered(|u| {
                                u.label(egui::RichText::new(&fc).size(12.0));
                            });
                            c[2].with_layout(egui::Layout::right_to_left(egui::Align::Center), |u| {
                                u.label(egui::RichText::new(&fr).size(12.0));
                            });
                        });
                    });
                });

                if draft.conflict {
                    ui.label(tr(
                        "同一区域已有新内容，尚未保存。请复制草稿后取消，重新打开查看最新内容。",
                        "This section changed while you were editing. Copy your draft, cancel and reopen to see the latest text.",
                    ));
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("确定", "OK"),
                    true,
                    tr("取消", "Cancel"),
                );
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });

        if ok {
            let si = self.sheet_idx;
            if let Some(before) = self.wb.capture_page_setup(si) {
                let mut after = before.clone();
                if !draft.overlay(&mut after) {
                    draft.conflict = true;
                    self.print_studio.hf_draft = Some(draft);
                    return;
                }
                if before == after {
                    self.dialogs.page_setup.hf_dlg = false;
                    return;
                }
                if self
                    .commit_peer_eq_meta(
                        si,
                        "更新页眉页脚",
                        sheetcore::sync::SheetMetaKind::PageSetup {
                            before: Box::new(before),
                            after: Box::new(after),
                        },
                    )
                    .is_ok()
                {
                    self.status = tr("已更新页眉页脚", "Header and footer updated").into();
                }
            }
            self.dialogs.page_setup.hf_dlg = false;
        } else if !open {
            self.dialogs.page_setup.hf_dlg = false;
        } else {
            self.print_studio.hf_draft = Some(draft);
        }
    }
}

#[cfg(test)]
mod m4_19;

#[cfg(test)]
mod calculation_readiness_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::model::{Cell, Value};

    #[test]
    fn preview_amount_and_date_fit_cell_clips_at_fractional_zooms() {
        let _env = TestEnv::new("preview-fit-numbers");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut out = Out::default();
        for (i, text) in ["24,326.33", "2025-01-01"].into_iter().enumerate() {
            let width = sheetcore::display::text_width(text, 11.0);
            let y = 30.0 * i as f32;
            let mut t = sheetcore::print::TextOp::simple(
                98.0 - width, y + 7.0, 11.0, text.into(), [0, 0, 0], i == 1, false, 0.0,
            );
            t.clip = Some([0.0, y, 100.0, 26.0]);
            t.layout_width = Some(width);
            out.texts.push(t);
        }
        for scale in [0.75, 1.0, 1.25, 1.5] {
            let page = Rect::from_min_size(Pos2::ZERO, Vec2::new(120.0, 80.0) * scale);
            let frame = ctx.run(egui::RawInput::default(), |c| {
                let painter = c.layer_painter(egui::LayerId::background());
                paint_out_on_egui(c, &painter, page, 80.0, &out,
                    &mut PreviewTextureCache::default(), false, None);
            });
            for t in &out.texts {
                let (text, clip) = frame.shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Text(run) if run.galley.text() == t.text => Some((run, s.clip_rect)),
                    _ => None,
                }).expect("all digits retained");
                assert!(text.pos.x + text.galley.size().x < clip.right(), "{} at {scale}", t.text);
            }
        }
    }

    #[test]
    fn hf_three_zone_split_and_compose_roundtrip() {
        let raw = "&L财务部&C资产负债表 &A&R第 &P 页 / 共 &N 页";
        let z = split_hf_zones(raw);
        assert_eq!(z[0], "财务部");
        assert_eq!(z[1], "资产负债表 &A");
        assert_eq!(z[2], "第 &P 页 / 共 &N 页");
        assert_eq!(compose_hf_zones(&z), raw);

        // 无 &L/&C/&R 前缀默认居中
        let plain = split_hf_zones("第 &P 页");
        assert_eq!(plain, ["", "第 &P 页", ""]);
        assert_eq!(compose_hf_zones(&plain), "&C第 &P 页");
    }

    #[test]
    fn pdf_font_pack_loads_embedded_and_optional_cjk_fallback() {
        let pack = build_pdf_font_pack().expect("embedded fonts parse");
        assert!(pack.bold.is_some(), "embedded bold font should be present");
        #[cfg(windows)]
        {
            // Windows 机器通常自带 msyh.ttc / simsun.ttc / Deng.ttf
            assert!(
                pack.fallback.is_some(),
                "Windows CJK .ttc/.ttf fallback font should load cleanly"
            );
        }
    }

    #[test]
    fn the_system_print_dialog_waits_for_the_driver_without_holding_the_window() {
        let _env = TestEnv::new("print-settings-wait");
        let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
        app.dialogs.page_setup.page_setup_printer = "slow".into();
        app.wb.sheet_mut(0).page.paper = 8;
        let (asked, was_asked) = std::sync::mpsc::channel();
        let (answer, driver) = std::sync::mpsc::channel::<()>();
        let ui = std::thread::current().id();
        app.prepare_system_print(move |options, media| {
            assert_ne!(std::thread::current().id(), ui);
            asked.send((options.printer.clone(), media)).unwrap();
            let _ = driver.recv();
            Some(vec![1, 2, 3])
        });
        let wait = std::time::Duration::from_secs(20);
        assert_eq!(was_asked.recv_timeout(wait).unwrap(), ("slow".into(), (8, false)));
        assert!(app.take_prepared_system_print().is_none());
        // Clicking again does not ask the driver twice.
        app.prepare_system_print(|_, _| panic!("asked twice"));
        answer.send(()).unwrap();
        let deadline = std::time::Instant::now() + wait;
        let (options, settings) = loop {
            if let Some(ready) = app.take_prepared_system_print() {
                break ready;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert_eq!((options.printer.as_str(), settings), ("slow", Some(vec![1, 2, 3])));
        assert!(app.print_studio.dialog_prep.is_none());
    }

    #[test]
    fn prepared_print_settings_are_dropped_after_a_change_and_not_awaited_forever() {
        let _env = TestEnv::new("print-settings-stale");
        let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
        app.dialogs.page_setup.page_setup_printer = "slow".into();
        app.prepare_system_print(|_, _| Some(vec![1]));
        app.wb.sheet_mut(0).page.landscape = true;
        assert!(app.take_prepared_system_print().is_none());
        assert!(app.print_studio.dialog_prep.is_none());
        assert!(app.status.contains("重新打开系统打印对话框"), "{}", app.status);

        // Without an answer the dialog opens with what the user chose for this printer before.
        app.print_studio.devmode_override =
            Some(native_print::DriverSettings { printer: "slow".into(), bytes: vec![7] });
        let (_answer, driver) = std::sync::mpsc::channel::<()>();
        app.prepare_system_print(move |_, _| {
            let _ = driver.recv();
            None
        });
        assert!(app.take_prepared_system_print().is_none());
        app.print_studio.dialog_prep.as_mut().unwrap().started -= PRINTER_WAIT;
        let (_, settings) = app.take_prepared_system_print().unwrap();
        assert_eq!(settings, Some(vec![7]));
    }

    #[test]
    fn background_pdf_exports_preserve_a_file_created_after_selection() {
        let env = TestEnv::new("pdf-target-changed");
        for whole_book in [false, true] {
            let file = env.path(if whole_book { "book.pdf" } else { "sheet.pdf" });
            let target = sheetcore::xlsx::SaveTarget::capture(&file).unwrap();
            std::fs::write(&file, b"external report").unwrap();
            let mut tasks = crate::output_jobs::OutputJobs::default();
            let mut wb = sheetcore::Workbook::new_blank();
            wb.sheet_mut(0).set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(42.), formula: None });
            let pack = build_pdf_font_pack().unwrap();
            let scope = if whole_book {
                crate::output_jobs::PdfScope::Workbook
            } else {
                crate::output_jobs::PdfScope::Sheet(0, None)
            };
            tasks.start_pdf(1, wb, target, scope, Some(pack)).unwrap();
            let result = tasks.take_pdf_receiver().recv_timeout(std::time::Duration::from_secs(30)).unwrap();
            assert!(result.unwrap_err().contains("其他进程创建"));
            assert_eq!(std::fs::read(&file).unwrap(), b"external report");
        }
    }

    #[test]
    fn print_studio_renders_single_facing_and_exports_workbook_pdf() {
        let _env = TestEnv::new("print_studio_smoke");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "利润表".into();
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Text("营业收入".into()), formula: None });
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Number(123456.78), formula: None });
        app.wb.sheets[0].page.watermark.text = "内部审阅".into();
        app.wb.sheets.push(sheetcore::Sheet::new("现金流量表"));
        app.wb.sheets[1].set(0, 0, Cell { value: Value::Text("经营现金流".into()), formula: None });

        app.dialogs.page_setup.print_preview = true;
        app.print_studio.facing_pages = true;
        app.print_studio.show_thumbnails = true;
        app.print_studio.show_margin_guides = true;
        let _ = ctx.run(egui::RawInput::default(), |c| {
            app.draw_print_studio(c);
        });
        assert!(app.dialogs.page_setup.print_preview);

        // 验证整簿 PDF 导出生成合法 PDF 与书签目录（TestEnv 已隔离 TEMP）
        let out_pdf = std::env::temp_dir().join("workbook_studio.pdf");
        app.export_workbook_pdf_to(&out_pdf);
        let bytes = std::fs::read(&out_pdf).expect("workbook pdf written");
        assert!(bytes.starts_with(b"%PDF-1."));
        let txt = String::from_utf8_lossy(&bytes);
        assert!(txt.contains("/Outlines"), "workbook PDF must contain /Outlines bookmarks");
    }

    #[test]
    fn page_break_reset_all_clears_manual_breaks() {
        let _env = TestEnv::new("pb_reset_all");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].page.row_breaks = vec![5, 10];
        app.wb.sheets[0].page.col_breaks = vec![3];
        app.ribbon_action("PageBreakResetAll", &ctx);
        assert!(app.wb.sheets[0].page.row_breaks.is_empty());
        assert!(app.wb.sheets[0].page.col_breaks.is_empty());
    }

    #[test]
    fn modern_header_footer_dialog_renders_and_initializes_draft() {
        let _env = TestEnv::new("modern_hf_dlg");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].page.header = "&L左&C中&R右".into();
        app.dialogs.page_setup.hf_dlg = true;
        let _ = ctx.run(egui::RawInput::default(), |c| {
            app.draw_modern_header_footer_dialog(c);
        });
        let draft = app.print_studio.hf_draft.as_ref().expect("draft initialized");
        assert_eq!(draft.header, ["左", "中", "右"]);
    }

    fn collect_studio_shapes<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::Shape>) {
        match shape {
            egui::Shape::Vec(v) => {
                for s in v {
                    collect_studio_shapes(s, out);
                }
            }
            other => out.push(other),
        }
    }

    #[test]
    fn print_studio_diffused_paper_shadow_and_high_contrast_invariance() {
        let _env = TestEnv::new("print_studio_shadow_hc");
        for th in [
            crate::theme::AppTheme::Light,
            crate::theme::AppTheme::EyeCare,
            crate::theme::AppTheme::Dark,
        ] {
            let pal = crate::theme::palette_for(th);
            let p_sh = preview_paper_shadow(pal);
            let t_sh = thumbnail_paper_shadow(pal);
            assert!(p_sh.blur >= 10 && p_sh.color.a() > 0, "{th:?} preview shadow must be diffused");
            assert!(t_sh.blur >= 4 && t_sh.color.a() > 0, "{th:?} thumbnail shadow must be diffused");
        }
        let hc_pal = crate::theme::palette_for(crate::theme::AppTheme::HighContrast);
        assert_eq!(preview_paper_shadow(hc_pal), egui::epaint::Shadow::NONE);
        assert_eq!(thumbnail_paper_shadow(hc_pal), egui::epaint::Shadow::NONE);
        assert_eq!(studio_desk_bg(hc_pal), Color32::BLACK);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        // 填充多页数据以便触发左侧缩略图导航条与双页对开预览
        for r in 0..95u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("科目-{r}").into()),
                    formula: None,
                },
            );
            app.wb.sheets[0].set(
                r,
                1,
                Cell {
                    value: Value::Number((r as f64 + 1.0) * 100.0),
                    formula: None,
                },
            );
        }
        app.dialogs.page_setup.print_preview = true;
        app.dialogs.page_setup.print_range = 2;
        app.print_studio.page_range_text = "1-2".into();
        app.print_studio.facing_pages = true;
        app.print_studio.show_thumbnails = true;
        app.print_studio.show_margin_guides = true;
        app.print_studio.watermark_open = true;

        let input = |t: f64| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            time: Some(t),
            ..Default::default()
        };

        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
        // 首帧完成弹窗与滚动区布局测量，第二帧检验完整弥散纸张阴影与缩略图阴影
        let _ = ctx.run(input(0.0), |c| {
            app.draw_print_studio(c);
        });
        let light_out = ctx.run(input(1.0), |c| {
            app.draw_print_studio(c);
        });
        let mut light_flat = Vec::new();
        for cs in &light_out.shapes {
            collect_studio_shapes(&cs.shape, &mut light_flat);
        }
        let blur_summary: Vec<(f32, f32, f32, u8)> = light_flat
            .iter()
            .filter_map(|s| match s {
                egui::Shape::Rect(r) if r.blur_width > 0.0 => {
                    Some((r.blur_width, r.rect.width(), r.rect.height(), r.fill.a()))
                }
                _ => None,
            })
            .collect();
        let light_paper_shadows = light_flat
            .iter()
            .filter(|s| matches!(s, egui::Shape::Rect(r) if (r.blur_width - 14.0).abs() < 0.5 && r.rect.height() > 200.0))
            .count();
        assert!(
            light_paper_shadows >= 2,
            "Light facing preview must emit diffused paper shadows for both sheets, got {light_paper_shadows}; blurred rects: {blur_summary:?}"
        );
        let light_thumb_shadows = light_flat
            .iter()
            .filter(|s| matches!(s, egui::Shape::Rect(r) if (r.blur_width - 6.0).abs() < 0.5))
            .count();
        assert!(
            light_thumb_shadows >= 2,
            "Light thumbnail rail must emit diffused shadows for thumbnails, got {light_thumb_shadows}; blurred rects: {blur_summary:?}"
        );

        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::HighContrast);
        let hc_out = ctx.run(input(2.0), |c| {
            app.draw_print_studio(c);
        });
        let mut hc_flat = Vec::new();
        for cs in &hc_out.shapes {
            collect_studio_shapes(&cs.shape, &mut hc_flat);
        }
        let hc_blurred = hc_flat
            .iter()
            .filter(|s| matches!(s, egui::Shape::Rect(r) if r.blur_width > 0.0))
            .count();
        assert_eq!(
            hc_blurred, 0,
            "HighContrast Print Studio must emit zero blurred shadow shapes"
        );

        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
    }

    #[test]
    fn print_studio_header_footer_tabs_and_warning_callout_render_cleanly() {
        let _env = TestEnv::new("print_studio_controls_smoke");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].page.scale = 50; // 触发 < 65% 可读性预警条（compact_button）
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Text("测试".into()), formula: None });
        app.dialogs.page_setup.print_preview = true;
        app.print_studio.watermark_open = true;

        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            ..Default::default()
        };
        let _ = ctx.run(input(), |c| {
            app.draw_print_studio(c);
        });

        app.dialogs.page_setup.hf_dlg = true;
        let _ = ctx.run(input(), |c| {
            app.draw_modern_header_footer_dialog(c);
        });
        if let Some(d) = app.print_studio.hf_draft.as_mut() {
            d.different_first = true;
            d.different_odd_even = true;
        }
        for tab in 0..=2u8 {
            if let Some(d) = app.print_studio.hf_draft.as_mut() {
                d.tab = tab;
            }
            let _ = ctx.run(input(), |c| {
                app.draw_modern_header_footer_dialog(c);
            });
        }
        assert!(app.dialogs.page_setup.hf_dlg);
    }

    #[test]
    fn print_studio_reuses_sheet_renderer_and_lru_evicts_past_64_pages() {
        let _env = TestEnv::new("print_studio_renderer_lru");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        for r in 0..4_000u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
        }
        app.wb.sheets[0].cf.dxfs.push(sheetcore::cf::Dxf {
            fill: Some([220, 252, 231]),
            ..Default::default()
        });
        app.wb.sheets[0].cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 3_999, 0)],
            rules: vec![sheetcore::cf::CfRule {
                kind: sheetcore::cf::CfKind::Avg {
                    above: true,
                    equal: false,
                    std_dev: 0,
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });

        let setup = app.wb.sheets[0].page.clone();
        app.caches.normal_page_breaks.print_preview_renderer_builds = 0;

        let (layout, first_ops, total) = app.cached_preview_layout_and_ops(&setup, 0);
        assert!(
            total >= 70,
            "expected >= 70 pages for 3200 rows, got {total}"
        );
        let ref_p0 = page_ops_with(&app.wb, 0, &layout, 0, None);
        assert_eq!(first_ops.rects.len(), ref_p0.rects.len());
        assert_eq!(first_ops.texts.len(), ref_p0.texts.len());

        // 连续翻页跨越 64 页缓存上限：不得重建 SheetRenderCache，也不得整表清空 page_ops。
        for p in 1..70 {
            let _ = app.cached_preview_layout_and_ops(&setup, p);
        }
        assert_eq!(
            app.caches.normal_page_breaks.print_preview_renderer_builds, 1,
            "SheetRenderCache must be built once and reused across all 70 pages"
        );
        let cache = app
            .caches
            .normal_page_breaks
            .print_preview
            .as_ref()
            .expect("preview cache present");
        assert_eq!(
            cache.page_ops.len(),
            crate::grid_render_cache::PRINT_PREVIEW_PAGE_OPS_CAP,
            "LRU eviction must keep 64 hot pages instead of clearing all entries"
        );
        for evicted in 0..6 {
            assert!(
                !cache.page_ops.contains_key(&evicted),
                "oldest page {evicted} should have been LRU-evicted"
            );
        }
        for hot in 6..70 {
            assert!(
                cache.page_ops.contains_key(&hot),
                "recent page {hot} should remain cached"
            );
        }

        // 重新访问第 6 页刷新其 LRU 时间戳，随后加载第 0 页应淘汰第 7 页而非第 6 页。
        let _ = app.cached_preview_layout_and_ops(&setup, 6);
        let _ = app.cached_preview_layout_and_ops(&setup, 0);
        let cache = app
            .caches
            .normal_page_breaks
            .print_preview
            .as_ref()
            .unwrap();
        assert!(cache.page_ops.contains_key(&6), "touched page 6 must remain cached");
        assert!(cache.page_ops.contains_key(&0), "newly loaded page 0 must be cached");
        assert!(!cache.page_ops.contains_key(&7), "now-oldest page 7 must be evicted");
        assert_eq!(app.caches.normal_page_breaks.print_preview_renderer_builds, 1);
    }

    #[test]
    fn print_preview_scaled_window_keeps_navigation_reachable() {
        let _env = TestEnv::new("print-preview-scaled-window");
        for size in [Vec2::new(506.0, 280.0), Vec2::new(608.0, 336.0)] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = SheetApp::new_with_context(&ctx, None);
            for row in [0, 100] {
                app.wb.sheets[0].set(row, 0, Cell { value: Value::Number(42.0), formula: None });
            }
            app.wb.sheets[0].page.row_breaks = vec![50];
            app.dialogs.page_setup.print_preview = true;
            app.print_studio.printers_requested = true;
            let screen = Rect::from_min_size(Pos2::ZERO, size);
            let draw = |app: &mut SheetApp, frame: u32, events| {
                ctx.run(egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(frame as f64 * 0.1),
                    events,
                    ..Default::default()
                }, |ctx| {
                    ui_kit::reset_dialog_blocking(ctx);
                    app.draw_print_studio(ctx);
                })
            };
            for frame in 0..4 {
                draw(&mut app, frame, vec![]);
            }
            let (setup, clip) = app.print_studio.last_page_setup_btn_rect.unwrap();
            assert!(clip.contains_rect(setup) && screen.contains_rect(setup));
            // 在左侧固定工具条上横向滚动，将右侧的整组翻页、缩放控件带入视口。
            draw(&mut app, 4, vec![
                egui::Event::PointerMoved(setup.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(-900.0, 0.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
            for frame in 5..8 {
                draw(&mut app, frame, vec![]);
            }
            let out = draw(&mut app, 8, vec![]);
            let (next, clip, bar) = ctx.data(|d| {
                d.get_temp::<(Rect, Rect, Rect)>(egui::Id::new("studio_nav_test_bounds"))
            }).unwrap();
            assert!(clip.contains_rect(next) && screen.contains_rect(bar),
                "{size:?}: toolbar {bar:?}, next {next:?} clipped to {clip:?}");
            assert!(out.shapes.iter().any(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == crate::i18n::pick("关闭", "Close") => {
                    let pos = t.galley.rect.translate(t.pos.to_vec2()).center();
                    s.clip_rect.contains(pos) && pos.y + 16.0 <= size.y
                }
                _ => false,
            }), "close button at {size:?}");
            let pos = next.center();
            let click = |pressed| egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            };
            draw(&mut app, 9, vec![egui::Event::PointerMoved(pos), click(true)]);
            draw(&mut app, 10, vec![click(false)]);
            assert_eq!(app.dialogs.page_setup.preview_page, 1, "next page at {size:?}");
        }
    }

    #[test]
    fn print_preview_fits_initial_paper_and_honors_manual_zoom() {
        let _env = TestEnv::new("print-preview-fit");
        for (width, height, landscape, facing) in [
            (1280.0, 820.0, false, false),
            (1280.0, 720.0, true, false),
            (910.0, 512.0, false, true),
            (760.0, 420.0, true, true),
        ] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = SheetApp::new_with_context(&ctx, None);
            for row in [0, 100] {
                app.wb.sheets[0].set(row, 0, Cell { value: Value::Number(42.0), formula: None });
            }
            app.wb.sheets[0].page.landscape = landscape;
            app.wb.sheets[0].page.row_breaks = vec![50];
            app.dialogs.page_setup.print_preview = true;
            app.print_studio.printers_requested = true;
            app.print_studio.facing_pages = facing;
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height));
            let draw = |app: &mut SheetApp, time, events| {
                ctx.run(egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                }, |ctx| {
                    ui_kit::reset_dialog_blocking(ctx);
                    app.draw_print_studio(ctx);
                })
            };
            for frame in 0..3 {
                draw(&mut app, frame as f64 * 0.2, vec![]);
            }
            let out = draw(&mut app, 0.6, vec![]);
            let (desk, content) = ctx.data(|d| {
                d.get_temp::<(Rect, Vec2)>(egui::Id::new("studio_desk_test_bounds"))
            }).unwrap();
            let paper = app.print_studio.last_paper_rect.unwrap();
            assert!(screen.contains_rect(desk) && desk.contains_rect(paper), "{screen:?}: {desk:?} {paper:?}");
            assert!(content.x <= desk.width() && content.y <= desk.height(),
                "initial paper overflow at {screen:?}: {content:?} in {desk:?}");
            assert!(app.print_studio.show_thumbnails);
            assert_eq!(app.dialogs.page_setup.preview_zoom, 1.0);
            let full_height = if facing { 410.0 } else { 510.0 };
            if height == 820.0 {
                assert!((paper.height() - full_height).abs() <= 1.0);
                continue;
            }
            assert!(paper.height() < full_height);
            let label = format!("{:.0}%", paper.height() * 100.0 / full_height);
            let pos = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    let center = t.galley.rect.translate(t.pos.to_vec2()).center();
                    s.clip_rect.contains(center).then_some(center)
                }
                _ => None,
            }).unwrap_or_else(|| panic!("missing zoom {label} at {screen:?}"));
            let click = |pressed| egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            };
            draw(&mut app, 0.7, vec![egui::Event::PointerMoved(pos), click(true)]);
            draw(&mut app, 0.8, vec![click(false)]);
            draw(&mut app, 1.0, vec![]);
            let reset = app.print_studio.last_paper_rect.unwrap();
            assert!((reset.height() - full_height).abs() <= 1.0, "100% at {screen:?}: {reset:?}");
            assert_eq!(app.wb.sheets[0].page.landscape, landscape);
            assert_eq!(app.wb.sheets[0].page.row_breaks, vec![50]);
            assert_eq!(app.undo.depth().0, 0);
        }
    }

    #[test]
    fn print_studio_margin_drag_and_watermark_slider_commit_only_once_on_release() {
        let _env = TestEnv::new("print_studio_drag_defer");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("利润表".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].page.watermark.text = "内部审阅".into();
        app.dialogs.page_setup.print_preview = true;
        app.print_studio.show_thumbnails = false;
        app.print_studio.facing_pages = false;
        app.print_studio.show_margin_guides = true;
        app.print_studio.watermark_open = true;

        let make_input = |t: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            time: Some(t),
            events,
            ..Default::default()
        };

        // 首两帧稳定弹窗布局并直接读取纸张矩形。
        let _ = ctx.run(make_input(0.0, vec![]), |c| app.draw_print_studio(c));
        let _ = ctx.run(make_input(0.1, vec![]), |c| app.draw_print_studio(c));
        let paper_rect = app
            .print_studio
            .last_paper_rect
            .expect("preview paper rect must be recorded");

        let ph = app
            .caches
            .normal_page_breaks
            .print_preview
            .as_ref()
            .unwrap()
            .layout
            .page_size
            .1;
        let orig_left = app.wb.sheets[0].page.margins[0];
        let s_pt = paper_rect.height() / ph;
        let lx = paper_rect.min.x + orig_left * 72.0 * s_pt;
        let mid_y = paper_rect.center().y;

        let undo_before = app.undo.depth().0;
        let doc_gen_before = app.doc_gen;
        let builds_before = app.caches.normal_page_breaks.print_preview_renderer_builds;

        // 1) 按下并连续 4 帧向右拖拽左边距参考线：拖拽过程中绝不提交 set_page / 不压撤销 / 不清缓存。
        let _ = ctx.run(
            make_input(
                0.2,
                vec![
                    egui::Event::PointerMoved(Pos2::new(lx, mid_y)),
                    egui::Event::PointerButton {
                        pos: Pos2::new(lx, mid_y),
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ),
            |c| app.draw_print_studio(c),
        );
        for (step, dx) in [12.0_f32, 24.0, 36.0, 48.0].into_iter().enumerate() {
            let pos = Pos2::new(lx + dx, mid_y);
            let _ = ctx.run(
                make_input(0.3 + step as f64 * 0.05, vec![egui::Event::PointerMoved(pos)]),
                |c| app.draw_print_studio(c),
            );
            assert!(
                app.print_studio.drag_margins.is_some(),
                "drag step {step} must update local drag_margins draft"
            );
            assert!(
                (app.wb.sheets[0].page.margins[0] - orig_left).abs() < 1e-6,
                "dragging margin must not commit to sheet.page before release"
            );
            assert_eq!(
                app.undo.depth().0,
                undo_before,
                "dragging margin must not push undo entries per frame"
            );
            assert_eq!(
                app.doc_gen, doc_gen_before,
                "dragging margin must not bump doc_gen or invalidate preview cache"
            );
            assert_eq!(
                app.caches.normal_page_breaks.print_preview_renderer_builds, builds_before,
                "dragging margin must not rebuild PrintPreviewCache"
            );
        }

        // 2) 松手释放：仅提交 1 次 set_page，产生恰好 1 条撤销记录。
        let drop_pos = Pos2::new(lx + 48.0, mid_y);
        let _ = ctx.run(
            make_input(
                0.6,
                vec![egui::Event::PointerButton {
                    pos: drop_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| app.draw_print_studio(c),
        );
        assert!(app.print_studio.drag_margins.is_none());
        assert!(
            app.wb.sheets[0].page.margins[0] > orig_left + 0.1,
            "margin should be committed after release, got {} vs {orig_left}",
            app.wb.sheets[0].page.margins[0]
        );
        assert_eq!(
            app.undo.depth().0,
            undo_before + 1,
            "releasing dragged margin must record exactly 1 undo entry"
        );

        // 3) 水印滑杆真实拖拽：将左侧面板滚至水印滑杆，连续拖拽期间不提交 set_page，松手后仅提交 1 条撤销。
        let (init_sl_rect, init_clip) = app
            .print_studio
            .last_wm_size_slider_rect
            .expect("watermark font size slider rect must be recorded");
        let left_hover = Pos2::new(init_sl_rect.center().x, init_clip.center().y);
        for k in 0..8 {
            let (sr, clip) = app.print_studio.last_wm_size_slider_rect.unwrap();
            if clip.contains(sr.center()) {
                break;
            }
            let _ = ctx.run(
                make_input(
                    0.7 + k as f64 * 0.03,
                    vec![
                        egui::Event::PointerMoved(left_hover),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: Vec2::new(0.0, -260.0),
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                ),
                |c| app.draw_print_studio(c),
            );
        }
        let (wm_slider_rect, wm_clip) = app
            .print_studio
            .last_wm_size_slider_rect
            .expect("watermark font size slider rect must be recorded");
        assert!(
            wm_clip.contains(wm_slider_rect.center()),
            "watermark slider must be scrolled into view: rect={wm_slider_rect:?} clip={wm_clip:?}"
        );
        let undo_before_wm = app.undo.depth().0;
        let orig_wm_size = app.wb.sheets[0].page.watermark.font_size;
        let track_y = wm_slider_rect.center().y;
        let start_x = wm_slider_rect.left() + 18.0;
        let _ = ctx.run(
            make_input(
                1.0,
                vec![
                    egui::Event::PointerMoved(Pos2::new(start_x, track_y)),
                    egui::Event::PointerButton {
                        pos: Pos2::new(start_x, track_y),
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ),
            |c| app.draw_print_studio(c),
        );
        for (step, dx) in [12.0_f32, 24.0, 42.0].into_iter().enumerate() {
            let pos = Pos2::new(start_x + dx, track_y);
            let _ = ctx.run(
                make_input(1.05 + step as f64 * 0.03, vec![egui::Event::PointerMoved(pos)]),
                |c| app.draw_print_studio(c),
            );
            assert!(
                app.print_studio.watermark_draft.is_some(),
                "watermark slider drag step {step} must maintain local watermark_draft"
            );
            assert_eq!(
                app.wb.sheets[0].page.watermark.font_size, orig_wm_size,
                "dragging watermark VectorSlider must not commit to sheet.page before release"
            );
            assert_eq!(
                app.undo.depth().0,
                undo_before_wm,
                "dragging watermark VectorSlider must not push undo entries per frame"
            );
        }
        let _ = ctx.run(
            make_input(
                1.2,
                vec![egui::Event::PointerButton {
                    pos: Pos2::new(start_x + 42.0, track_y),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| app.draw_print_studio(c),
        );
        assert!(app.print_studio.watermark_draft.is_none());
        assert!(
            (app.wb.sheets[0].page.watermark.font_size - orig_wm_size).abs() > 0.5,
            "watermark font_size should commit after slider release"
        );
        assert_eq!(
            app.undo.depth().0,
            undo_before_wm + 1,
            "releasing dragged watermark slider must record exactly 1 undo entry"
        );

        // 4) 折叠水印面板时必须立即提交未落地的 watermark_draft，防止悬空残留。
        let draft_key = app.print_studio_draft_key();
        let undo_before_collapse = app.undo.depth().0;
        let mut collapse_draft = app.wb.sheets[0].page.watermark.clone();
        collapse_draft.text = "折叠前草稿".into();
        app.print_studio.watermark_draft = Some((draft_key, collapse_draft));
        let (wm_hdr_rect, wm_hdr_clip) = app
            .print_studio
            .last_wm_header_rect
            .expect("watermark header rect recorded");
        assert!(wm_hdr_clip.contains(wm_hdr_rect.center()));
        let hdr_pos = wm_hdr_rect.center();
        let _ = ctx.run(
            make_input(
                1.3,
                vec![
                    egui::Event::PointerMoved(hdr_pos),
                    egui::Event::PointerButton {
                        pos: hdr_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ),
            |c| app.draw_print_studio(c),
        );
        let _ = ctx.run(
            make_input(
                1.35,
                vec![egui::Event::PointerButton {
                    pos: hdr_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| app.draw_print_studio(c),
        );
        assert!(!app.print_studio.watermark_open, "watermark section should collapse");
        assert!(
            app.print_studio.watermark_draft.is_none(),
            "collapsing watermark section must clear watermark_draft"
        );
        assert_eq!(
            app.wb.sheets[0].page.watermark.text, "折叠前草稿",
            "collapsing watermark section must flush watermark_draft to sheet.page"
        );
        assert_eq!(app.undo.depth().0, undo_before_collapse + 1);

        // 5) 点击「高级页面设置…」前必须先提交 watermark_draft，使页面设置草稿拿到最新水印。
        let mut ps_wm_draft = app.wb.sheets[0].page.watermark.clone();
        ps_wm_draft.text = "进页面设置前草稿".into();
        app.print_studio.watermark_draft = Some((draft_key, ps_wm_draft));
        for k in 0..4 {
            let (btn_r, btn_clip) = app.print_studio.last_page_setup_btn_rect.unwrap();
            if btn_clip.contains(btn_r.center()) {
                break;
            }
            let _ = ctx.run(
                make_input(
                    1.4 + k as f64 * 0.03,
                    vec![
                        egui::Event::PointerMoved(left_hover),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: Vec2::new(0.0, -260.0),
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                ),
                |c| app.draw_print_studio(c),
            );
        }
        let (ps_btn_rect, ps_btn_clip) = app
            .print_studio
            .last_page_setup_btn_rect
            .expect("page setup button rect recorded");
        assert!(ps_btn_clip.contains(ps_btn_rect.center()));
        let ps_pos = ps_btn_rect.center();
        let _ = ctx.run(
            make_input(
                1.6,
                vec![
                    egui::Event::PointerMoved(ps_pos),
                    egui::Event::PointerButton {
                        pos: ps_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ),
            |c| app.draw_print_studio(c),
        );
        let _ = ctx.run(
            make_input(
                1.65,
                vec![egui::Event::PointerButton {
                    pos: ps_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| app.draw_print_studio(c),
        );
        assert!(app.dialogs.page_setup.page_setup_open);
        assert!(app.print_studio.watermark_draft.is_none());
        assert_eq!(
            app.dialogs.page_setup.page_setup_draft.watermark.text,
            "进页面设置前草稿",
            "opening Page Setup must flush watermark_draft before snapshotting sheet.page"
        );
    }

    #[test]
    fn print_studio_png_export_runs_in_background_and_reuses_preview_cache() {
        let env = TestEnv::new("print_studio_png_bg");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("资产负债表".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Number(987654.32),
                formula: None,
            },
        );
        app.print_studio.png_dpi = 150;
        app.dialogs.page_setup.print_preview = true;

        // 1) 命中 PrintPreviewCache：直接复用已缓存的 Arc<Out>，异步在后台线程光栅化/编码/落盘。
        let _ = ctx.run(egui::RawInput::default(), |c| app.draw_print_studio(c));
        let cached_png = env.path("page1_cached.png");
        app.export_current_page_png_to(&cached_png);
        assert!(
            app.tasks.png_export.is_some(),
            "PNG export must dispatch asynchronously rather than blocking UI thread"
        );
        assert_eq!(
            app.tasks.png_export_last_cached,
            Some(true),
            "PNG export must reuse cached PrintPreviewCache Arc<Out> on hit"
        );

        let started = std::time::Instant::now();
        while app.tasks.png_export.is_some() {
            assert!(started.elapsed().as_secs() < 30, "background PNG export timed out");
            app.csv_job_ui(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let bytes1 = std::fs::read(&cached_png).expect("cached PNG written");
        assert!(bytes1.starts_with(b"\x89PNG\r\n\x1a\n"));
        let img1 = image::load_from_memory(&bytes1).expect("decode cached PNG").to_rgb8();
        assert!(img1.width() > 500 && img1.height() > 500);
        assert!(
            app.status.contains("PNG"),
            "completion status should report PNG export, got: {}",
            app.status
        );

        // 2) 缓存未命中：同样在后台线程生成分页与 Out，不阻塞 UI 线程。
        app.caches.normal_page_breaks.print_preview = None;
        let uncached_png = env.path("page1_uncached.png");
        app.export_current_page_png_to(&uncached_png);
        assert!(app.tasks.png_export.is_some());
        assert_eq!(
            app.tasks.png_export_last_cached,
            Some(false),
            "cache miss must render in background thread"
        );
        let started = std::time::Instant::now();
        while app.tasks.png_export.is_some() {
            assert!(started.elapsed().as_secs() < 30, "background PNG export timed out");
            app.csv_job_ui(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let bytes2 = std::fs::read(&uncached_png).expect("uncached PNG written");
        assert!(bytes2.starts_with(b"\x89PNG\r\n\x1a\n"));
        let img2 = image::load_from_memory(&bytes2).expect("decode uncached PNG").to_rgb8();
        assert_eq!(img1.dimensions(), img2.dimensions());

        // 3) M7/M9：在标签 A 启动后台 PNG 导出后立即切至标签 B（标签 A 变为 Parked），
        //    停泊标签的 png_export 必须在标签 B 下被轮询完成并清为 None，避免 busy_ui 永久空转。
        let parked_png = env.path("page1_parked.png");
        app.export_current_page_png_to(&parked_png);
        assert!(app.tasks.png_export.is_some());
        crate::doc_io::tabs::open_detached_workbook_in_new_tab(
            &mut *app,
            sheetcore::Workbook::new_blank(),
            String::new(),
            None,
        );
        assert!(app.tasks.png_export.is_none(), "active tab B has no PNG export");
        let has_parked_png = |app: &SheetApp| {
            app.workspace.tabs.iter().any(|t| {
                matches!(
                    t,
                    crate::doc_session::TabSlot::Parked(d) if d.core.tasks.png_export.is_some()
                )
            })
        };
        assert!(has_parked_png(&app), "parked tab A should own the in-flight PNG export");
        let started = std::time::Instant::now();
        while has_parked_png(&app) {
            assert!(
                started.elapsed().as_secs() < 30,
                "parked tab PNG export must be polled and cleared without switching back"
            );
            app.csv_job_ui(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let bytes3 = std::fs::read(&parked_png).expect("parked tab PNG written");
        assert!(bytes3.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn parked_tab_png_export_error_attaches_notice_to_owning_tab_only() {
        let _env = TestEnv::new("parked-png-err-notice-isolation");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("报表A".into()),
                formula: None,
            },
        );
        let uid_a = app.doc_uid;

        // Enqueue a failing background PNG export on Tab A, then switch to Tab B so Tab A is parked.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Err("目标目录不可写".into())).expect("send png export error");
        app.tasks.png_export = Some(rx);

        crate::doc_io::tabs::open_detached_workbook_in_new_tab(
            &mut *app,
            sheetcore::Workbook::new_blank(),
            String::new(),
            None,
        );
        let uid_b = app.doc_uid;
        assert_eq!(app.workspace.tabs.len(), 2, "Tab A must be parked when opening Tab B");
        assert_ne!(uid_a, uid_b);
        assert!(app.doc.load.notice.is_none());

        // Poll from active Tab B: parked Tab A's error must attach to Tab A's parked DocLoadState,
        // NOT leak onto unrelated active Tab B.
        app.csv_job_ui(&ctx);
        assert!(
            app.doc.load.notice.is_none(),
            "parked Tab A PNG error must NOT leak onto active Tab B: {:?}",
            app.doc.load.notice
        );
        let parked_a_notice = app
            .workspace
            .tabs
            .iter()
            .find_map(|t| match t {
                crate::doc_session::TabSlot::Parked(d) if d.core.doc_uid == uid_a => {
                    d.state.load.notice.clone()
                }
                _ => None,
            })
            .expect("parked Tab A must record its own png_export_err notice");
        assert_eq!(parked_a_notice.tag, Some("png_export_err"));
        assert_eq!(parked_a_notice.target_doc_uid, Some(uid_a));
        assert!(parked_a_notice.detail.contains("目标目录不可写"));

        // Switching back to Tab A surfaces Tab A's notice cleanly.
        app.switch_tab(0);
        assert_eq!(app.doc_uid, uid_a);
        let restored = app
            .doc
            .load
            .notice
            .as_ref()
            .expect("Tab A notice must surface upon switching back");
        assert_eq!(restored.tag, Some("png_export_err"));
        assert_eq!(restored.target_doc_uid, Some(uid_a));
    }

    #[test]
    fn native_print_streaming_renders_one_page_at_a_time_across_mixed_sheets() {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].name = "资产负债表".into();
        wb.sheets[0].page.paper = 9; // A4 portrait
        wb.sheets[0].page.landscape = false;
        wb.sheets[0].page.print_comments = 1; // At end
        for r in 0..160u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("科目-{r}").into()),
                    formula: None,
                },
            );
        }
        wb.sheets[0].notes.insert(
            sheetcore::model::CellRef { row: 0, col: 0 },
            sheetcore::notes::Note {
                r: 0,
                c: 0,
                author: "审计员".into(),
                text: "请核对期初余额".into(),
            },
        );

        let mut sh2 = sheetcore::Sheet::new("利润表");
        sh2.page.paper = 8; // A3 landscape B&W
        sh2.page.landscape = true;
        sh2.page.black_and_white = true;
        for r in 0..100u32 {
            sh2.set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64 * 10.0),
                    formula: None,
                },
            );
        }
        wb.sheets.push(sh2);

        let plan = build_native_print_plan(&wb, 0, 1, &[], 0, 0, 1, 1, "", false)
            .expect("build plan");
        assert_eq!(plan.media_specs.len(), 2);
        assert_eq!(plan.media_specs[0].paper_code, 9);
        assert!(!plan.media_specs[0].landscape);
        assert!(!plan.media_specs[0].black_and_white);
        assert_eq!(plan.media_specs[1].paper_code, 8);
        assert!(plan.media_specs[1].landscape);
        assert!(plan.media_specs[1].black_and_white);

        let s0_expected_pages = plan.sheets[0].page_indices.len();
        let s1_expected_pages = plan.sheets[1].page_indices.len();
        assert!(s0_expected_pages >= 3);
        assert!(s1_expected_pages >= 2);

        let mut stream = NativePrintPageStream::new(&wb, plan.sheets);
        // 迭代开始前不得预生成任何渲染器或整页 Out。
        assert!(stream.renderer.is_none());
        assert!(stream.pending_comments.is_empty());

        let mut seen_a4 = 0usize;
        let mut seen_a3 = 0usize;
        let mut saw_comment_summary = false;
        while let Some(page_res) = stream.next() {
            let page = page_res.expect("stream page");
            if page.spec.paper_code == 9 {
                seen_a4 += 1;
                if page
                    .out
                    .texts
                    .iter()
                    .any(|t| t.text.contains("批注汇总"))
                {
                    saw_comment_summary = true;
                }
            } else {
                assert_eq!(page.spec.paper_code, 8);
                assert!(page.spec.landscape && page.spec.black_and_white);
                seen_a3 += 1;
            }
            // 每页用完即释放，不把全量 Out 收集进 Vec。
            drop(page);
        }
        assert!(saw_comment_summary, "comment summary page should stream after sheet 0 pages");
        assert_eq!(seen_a4, s0_expected_pages + 1);
        assert_eq!(seen_a3, s1_expected_pages);
        assert!(
            stream.renderer.is_none(),
            "renderer must be dropped once stream completes"
        );
    }

    #[test]
    fn preview_texture_cache_downscales_images_beyond_gpu_side_limit() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(20, 9_000)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        for (gpu_side, expected) in [(16_384, PREVIEW_TEXTURE_MAX_SIDE), (2_048, 2_048)] {
            let ctx = egui::Context::default();
            let input = egui::RawInput { max_texture_side: Some(gpu_side), ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                let mut cache = PreviewTextureCache::default();
                let tex = cache.get_or_load(ctx, "long", png.get_ref()).unwrap();
                assert_eq!(tex.size()[1], expected);
                assert!(tex.size()[0] >= 1);
            });
        }
    }

    #[test]
    fn preview_texture_cache_lru_holds_over_48_without_clear_thrash_and_clears_on_tab_switch() {
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41,
            0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
            0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let ctx = egui::Context::default();
        let mut cache = PreviewTextureCache::default();
        assert!(PREVIEW_TEXTURE_LRU_CAP >= 128);
        cache.sync_doc(1, 1);

        // Load 100 distinct keys (> old 48-entry wipe threshold): none may be evicted.
        for i in 0..100usize {
            let h = cache.get_or_load(&ctx, &format!("pic_{i}"), PNG_1X1);
            assert!(h.is_some());
        }
        assert_eq!(cache.len(), 100);

        // Fill to capacity, touch pic_0 so it stays hot, then push 10 more to trigger single-item LRU eviction.
        for i in 100..PREVIEW_TEXTURE_LRU_CAP {
            assert!(cache.get_or_load(&ctx, &format!("pic_{i}"), PNG_1X1).is_some());
        }
        assert_eq!(cache.len(), PREVIEW_TEXTURE_LRU_CAP);
        assert!(cache.get_or_load(&ctx, "pic_0", PNG_1X1).is_some());
        for i in PREVIEW_TEXTURE_LRU_CAP..(PREVIEW_TEXTURE_LRU_CAP + 10) {
            assert!(cache.get_or_load(&ctx, &format!("pic_{i}"), PNG_1X1).is_some());
        }
        assert_eq!(cache.len(), PREVIEW_TEXTURE_LRU_CAP);
        assert!(cache.textures.contains_key("pic_0"), "recently touched key must survive LRU eviction");
        assert!(!cache.textures.contains_key("pic_1"), "oldest untouched key must be evicted first");

        // Switching workbook tabs or bumping wb_epoch (in-place restore) must release all GPU textures immediately.
        cache.sync_doc(1, 2);
        assert!(cache.is_empty());
        assert!(cache.get_or_load(&ctx, "pic_epoch2", PNG_1X1).is_some());
        cache.sync_doc(2, 1);
        assert!(cache.is_empty());
        assert!(cache.get_or_load(&ctx, "pic_after", PNG_1X1).is_some());
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn transient_ui_and_gpu_lifecycle_zero_residual_across_sheet_switch_delete_restore_and_tab_close() {
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41,
            0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
            0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let _env = TestEnv::new("transient-ui-gpu-lifecycle-unified");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet3"));

        let mut frame = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0));
        let mut t = 1.0_f64;
        let mut step = |app: &mut SheetApp| {
            t += 0.05;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    ..Default::default()
                },
                |c| eframe::App::update(app, c, &mut frame),
            );
        };
        // Prime `app.caches.ui_ctx` via a real frame.
        step(&mut *app);
        assert!(app.caches.ui_ctx.is_some());

        let seed_all = |app: &mut SheetApp, with_texture: bool| {
            let key = app.print_studio_draft_key();
            crate::frame_pipeline::open_status_zoom_popover_for_test(
                &ctx,
                key.0,
                key.1,
                key.2,
                app.doc.view.zoom,
            );
            if with_texture {
                app.print_studio.preview_textures.sync_doc(key.0, key.1);
                assert!(app
                    .print_studio
                    .preview_textures
                    .get_or_load(&ctx, "pic_live", PNG_1X1)
                    .is_some());
            }
            app.print_studio.drag_margins = Some((key, [0.4, 0.4, 0.6, 0.6]));
            app.print_studio.watermark_draft = Some((
                key,
                sheetcore::page::WatermarkConfig {
                    text: "机密草稿".into(),
                    ..Default::default()
                },
            ));
            app.dialogs.page_setup.hf_dlg = true;
            app.print_studio.hf_draft = Some(Box::new(HfDraft {
                doc_uid: key.0,
                wb_epoch: key.1,
                sheet_id: key.2,
                header: ["左侧页眉".into(), "中央标题".into(), "右侧页眉".into()],
                ..Default::default()
            }));
            app.chart_studio.active_popover = Some(Box::new(crate::chart_ui::ChartPopoverState {
                chart_idx: 0,
                chart_uid: 77,
                anchor_rect: Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(40.0, 40.0)),
                opened_pass: 1,
                body: crate::chart_ui::ChartPopoverBody::Elements,
            }));
            app.chart_studio.inline_title_modal = Some(crate::canvas_objects::ObjectDraft::new(0, ("旧标题".into(), "旧副标题".into())));
            assert!(crate::frame_pipeline::status_zoom_popover_open(&ctx));
        };

        // 1) Sheet switch: actively closes zoom popover, sheet print drafts, and chart transient overlays.
        seed_all(&mut *app, true);
        assert!(app.switch_sheet_view(1));
        assert!(
            !crate::frame_pipeline::status_zoom_popover_open(&ctx),
            "sheet switch must actively close StatusZoomPopoverState"
        );
        assert!(app.print_studio.drag_margins.is_none());
        assert!(app.print_studio.watermark_draft.is_none());
        assert!(app.print_studio.hf_draft.is_none());
        assert!(app.chart_studio.active_popover.is_none());
        assert!(app.chart_studio.inline_title_modal.is_none());

        // 2) Sheet delete (same sheet_idx == 0, DIFFERENT sheet.identity):
        //    active close + defensive stale-identity rejection.
        assert!(app.switch_sheet_view(0));
        let deleted_sheet_id = app.wb.sheet(0).identity;
        seed_all(&mut *app, false);
        app.chart_studio.pending_undo = Some((0, "chart drag".into(), Default::default()));
        app.delete_sheet_immediate(0);
        assert_eq!(app.sheet_idx, 0);
        assert_ne!(app.wb.sheet(0).identity, deleted_sheet_id);
        assert!(
            !crate::frame_pipeline::status_zoom_popover_open(&ctx),
            "deleting active sheet must close StatusZoomPopoverState even when sheet_idx stays 0"
        );
        assert!(app.print_studio.drag_margins.is_none());
        assert!(app.print_studio.watermark_draft.is_none());
        assert!(app.print_studio.hf_draft.is_none());
        assert!(app.chart_studio.active_popover.is_none());
        assert!(app.chart_studio.inline_title_modal.is_none());
        assert!(app.chart_studio.pending_undo.is_none());

        // Defensive guard: stale sheet_identity injected for zoom popover or hf_draft must not leak.
        let stale_key = (app.doc_uid, app.workspace.wb_epoch, deleted_sheet_id);
        crate::frame_pipeline::open_status_zoom_popover_for_test(
            &ctx,
            stale_key.0,
            stale_key.1,
            stale_key.2,
            1.0,
        );
        app.dialogs.page_setup.hf_dlg = true;
        app.print_studio.hf_draft = Some(Box::new(HfDraft {
            doc_uid: stale_key.0,
            wb_epoch: stale_key.1,
            sheet_id: stale_key.2,
            header: ["LEAKED".into(), String::new(), String::new()],
            ..Default::default()
        }));
        let (eff_base, _) = app.current_studio_effective_setup();
        assert!(
            !eff_base.header.contains("LEAKED"),
            "stale sheet_id HfDraft must not bleed into surviving sheet's effective PageSetup"
        );
        step(&mut *app);
        assert!(
            !crate::frame_pipeline::status_zoom_popover_open(&ctx),
            "draw-time sheet_identity guard must auto-close stale zoom popover"
        );
        app.dialogs.page_setup.hf_dlg = false;
        app.print_studio.hf_draft = None;

        // 3) In-place restore (same doc_uid, bumped wb_epoch):
        //    must release GPU preview textures and all drafts + zoom popover.
        let uid_before = app.doc_uid;
        let epoch_before = app.workspace.wb_epoch;
        seed_all(&mut *app, true);
        assert_eq!(app.print_studio.preview_textures.len(), 1);
        app.chart_studio.pending_undo = Some((0, "restore test".into(), Default::default()));
        crate::doc_io::tabs::replace_active_workbook_with_restored(
            &mut *app,
            sheetcore::Workbook::new_blank(),
            "restored".into(),
            None,
        );
        assert_eq!(app.doc_uid, uid_before, "in-place restore preserves doc_uid");
        assert_ne!(app.workspace.wb_epoch, epoch_before, "in-place restore bumps wb_epoch");
        assert!(
            app.print_studio.preview_textures.is_empty(),
            "in-place restore must release GPU preview textures"
        );
        assert!(app.print_studio.drag_margins.is_none());
        assert!(app.print_studio.watermark_draft.is_none());
        assert!(app.print_studio.hf_draft.is_none());
        assert!(!crate::frame_pipeline::status_zoom_popover_open(&ctx));
        assert!(app.chart_studio.active_popover.is_none());
        assert!(app.chart_studio.pending_undo.is_none());

        // Defensive wb_epoch guard: stale epoch with same doc_uid & sheet_id auto-closes on draw.
        let cur_sid = app.wb.sheet(0).identity;
        crate::frame_pipeline::open_status_zoom_popover_for_test(
            &ctx,
            uid_before,
            epoch_before,
            cur_sid,
            1.0,
        );
        step(&mut *app);
        assert!(
            !crate::frame_pipeline::status_zoom_popover_open(&ctx),
            "draw-time wb_epoch guard must auto-close zoom popover after in-place restore"
        );

        // 4) Tab close (active tab close, parked tab close, and last tab close):
        // 4a. Open tab 2, seed all state including GPU textures, close active tab 2.
        crate::doc_io::tabs::open_in_new_tab(&mut *app, std::path::PathBuf::new());
        assert_eq!(app.workspace.tabs.len(), 2);
        seed_all(&mut *app, true);
        assert_eq!(app.print_studio.preview_textures.len(), 1);
        let active_idx = app.workspace.active_tab;
        crate::doc_io::tabs::force_close_tab(&mut *app, active_idx);
        assert_eq!(app.workspace.tabs.len(), 1);
        assert!(
            app.print_studio.preview_textures.is_empty(),
            "closing active tab must release GPU preview textures"
        );
        assert!(app.print_studio.drag_margins.is_none());
        assert!(app.print_studio.watermark_draft.is_none());
        assert!(app.print_studio.hf_draft.is_none());
        assert!(!crate::frame_pipeline::status_zoom_popover_open(&ctx));

        // 4b. Open tab 2, switch back to tab 1 (so tab 2 is parked), load GPU texture on tab 1,
        //     close parked tab 2 -> tab 1's live GPU texture stays intact.
        crate::doc_io::tabs::open_in_new_tab(&mut *app, std::path::PathBuf::new());
        assert_eq!(app.workspace.tabs.len(), 2);
        crate::doc_io::tabs::switch_tab(&mut *app, 0);
        let tab1_uid = app.doc_uid;
        let tab1_epoch = app.workspace.wb_epoch;
        app.print_studio.preview_textures.sync_doc(tab1_uid, tab1_epoch);
        assert!(app
            .print_studio
            .preview_textures
            .get_or_load(&ctx, "tab1_live", PNG_1X1)
            .is_some());
        crate::doc_io::tabs::force_close_tab(&mut *app, 1);
        assert_eq!(app.workspace.tabs.len(), 1);
        assert_eq!(
            app.print_studio.preview_textures.len(),
            1,
            "closing an unrelated parked tab must not wipe the active tab's live preview textures"
        );

        // 4c. Close the final remaining tab -> must wipe GPU textures, drafts, and zoom popover.
        seed_all(&mut *app, true);
        crate::doc_io::tabs::force_close_tab(&mut *app, 0);
        assert!(
            app.print_studio.preview_textures.is_empty(),
            "closing the final tab must release GPU preview textures"
        );
        assert!(app.print_studio.drag_margins.is_none());
        assert!(app.print_studio.watermark_draft.is_none());
        assert!(app.print_studio.hf_draft.is_none());
        assert!(!crate::frame_pipeline::status_zoom_popover_open(&ctx));

        // 5) In-place `.take()` header/footer dialog roundtrip preserves edits without per-frame cloning.
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.dialogs.page_setup.hf_dlg = true;
        let expected_key = app.print_studio_draft_key();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t + 0.1),
                ..Default::default()
            },
            |c| app.draw_modern_header_footer_dialog(c),
        );
        let hf = app
            .print_studio
            .hf_draft
            .as_mut()
            .expect("hf_draft must be initialized and restored after first frame");
        assert!(hf.matches_key(expected_key));
        hf.header[1] = "合并利润表".into();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t + 0.2),
                ..Default::default()
            },
            |c| app.draw_modern_header_footer_dialog(c),
        );
        assert_eq!(
            app.print_studio
                .hf_draft
                .as_ref()
                .expect("hf_draft must stay alive while hf_dlg is open")
                .header[1],
            "合并利润表"
        );
    }
}

// Exercise native page planning and preview without submitting a print job.
#[cfg(test)]
#[test] // #1478
fn print_selection_preview_pages_and_embedded_pdf_keep_both_islands_without_the_gap() {
    let env = crate::test_env::TestEnv::new("m2x04-print");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, (go, counts)) in [
        ("A1:B2", [1, 0, 0]),
        ("A1:F8", [1, 1, 1]),
        ("A1:B2,E7:F8", [1, 0, 1]),
        ("E7:F8,A1:B2", [1, 0, 1]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        for (r, c, n) in [(0, 0, 101.), (3, 2, 303.), (6, 4, 505.)] {
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
                r,
                c,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(n),
                    formula: None,
                },
            );
        }
        a.print_studio.printers_requested = true;
        a.goto_ref_from_dialog(go).unwrap();
        a.print_studio.scope = 2;
        let initial = a.wb.sheet(0).page.print_area;
        let (_, eff) = a.current_studio_effective_setup();
        let text = |out: &Out| {
            out.texts
                .iter()
                .map(|t| t.text.to_string())
                .collect::<Vec<_>>()
        };
        let (layout, preview, _) = a.cached_preview_layout_and_ops(&eff, 0);
        let mut seen = text(&preview);
        for n in 1..layout.pages.len() {
            seen.extend(text(&a.cached_preview_layout_and_ops(&eff, n).1));
        }
        let d = &a.dialogs.page_setup;
        let plan = build_native_print_plan(
            &a.wb,
            a.sheet_idx,
            a.print_studio.scope,
            &a.print_regions(),
            d.print_range,
            d.preview_page,
            d.print_from,
            d.print_to,
            &a.print_studio.page_range_text,
            true,
        )
        .unwrap();
        let pages = NativePrintPageStream::new(&a.wb, plan.sheets)
            .flat_map(|p| text(&p.unwrap().out))
            .collect::<Vec<_>>();
        let file = env.path(&format!("areas-{i}.pdf"));
        a.export_pdf_from_studio_to(&file);
        let report = sheetcore::pdf_import::inspect_pdf(
            &std::fs::read(&file).unwrap(),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        let pdf = report
            .preview_rows
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        for (label, lines) in [("preview", seen), ("pages", pages), ("pdf", pdf)] {
            let joined = lines.join(" ");
            let got = ["101", "303", "505"].map(|s| {
                joined
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|v| *v == s)
                    .count()
            });
            assert_eq!(got, counts, "{go} {label}: {lines:?}");
        }
        assert_eq!(a.wb.sheet(0).page.print_area, initial);
    }
}

// Exercise native page planning and preview without submitting a print job.
#[cfg(test)]
#[test]
fn changing_only_the_secondary_print_region_invalidates_page_two_but_preserves_page_one() {
    let env = crate::test_env::TestEnv::new("m2x04-second-page");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    a.print_studio.printers_requested = true;
    a.print_studio.scope = 2;
    for (r, c, n) in [(0, 0, 101.), (3, 2, 303.), (6, 4, 505.)] {
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
            r,
            c,
            sheetcore::Cell {
                value: sheetcore::Value::Number(n),
                formula: None,
            },
        );
    }
    crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0)
        .page
        .print_area = Some((3, 2, 3, 2));
    let contains = |out: &Out, n: &str| out.texts.iter().any(|t| t.text.as_str() == n);
    for (addresses, anchor, other) in [
        ("A1:B2,E7:F8", "101", "505"),
        ("A1:B2,C4:D5", "101", "303"),
        ("C4:D5,A1:B2", "303", "101"),
        ("E7:F8,A1:B2", "505", "101"),
    ] {
        a.goto_ref_from_dialog(addresses).unwrap();
        let (_, eff) = a.current_studio_effective_setup();
        let (layout, first, total) = a.cached_preview_layout_and_ops(&eff, 0);
        assert_eq!(total, 2);
        let (same, second, _) = a.cached_preview_layout_and_ops(&eff, 1);
        assert!(std::sync::Arc::ptr_eq(&layout, &same));
        let regions = a.print_regions();
        assert_eq!(regions.len(), 2);
        for (page, area) in regions.iter().enumerate() {
            let mut single = eff.clone();
            single.print_area = Some(*area);
            let single_plan = sheetcore::print::paginate(a.wb.sheet(0), &single);
            assert_eq!(layout.pages[page], single_plan.pages[0]);
            assert_eq!(layout.page_scale(page), single_plan.scale);
        }
        for needle in ["101", "303", "505"] {
            assert_eq!(
                contains(&first, needle),
                needle == anchor,
                "{addresses} first"
            );
            assert_eq!(
                contains(&second, needle),
                needle == other,
                "{addresses} second"
            );
        }
        let plan = build_native_print_plan(&a.wb, 0, 2, &regions, 2, 0, 1, 1, "2", true).unwrap();
        let pages = NativePrintPageStream::new(&a.wb, plan.sheets)
            .map(|p| p.unwrap().out)
            .collect::<Vec<_>>();
        assert_eq!(pages.len(), 1);
        assert!(contains(&pages[0], other));
        assert!(!contains(&pages[0], anchor));
        assert_eq!(a.wb.sheet(0).page.print_area, Some((3, 2, 3, 2)));
    }
}

// The workbook's primary area can coincide with any of the temporary selections.
#[cfg(test)]
#[test]
fn print_1478_selection_replaces_286_union_in_preview_native_plan_and_pdf() {
    use crate::test_env::FixtureSheets as _;
    let env = crate::test_env::TestEnv::new("print-286-1478");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    a.print_studio.printers_requested = true;
    let sh = a.wb.fixture_sheet_mut(0);
    for (r, c, amount) in [(0, 0, 101.), (3, 2, 303.), (6, 4, 505.)] {
        sh.set(r, c, sheetcore::Cell { value: sheetcore::Value::Number(amount), formula: None });
    }
    sh.page.replace_print_area(Some((0, 0, 1, 1)));
    sh.page.print_area_union = vec![(0, 0, 1, 1), (6, 4, 7, 5)];
    let original = sh.page.clone();
    let amount = |out: &Out| {
        let found: Vec<_> = out.texts.iter()
            .filter_map(|t| t.text.parse::<u32>().ok())
            .filter(|v| [101, 303, 505].contains(v))
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
        found[0]
    };
    for (i, (scope, address, page, expected)) in [
        (0, "A1:B2", "", vec![101, 505]),
        (2, "A1:B2", "", vec![101]),
        (2, "A1:B2,C4:D5", "", vec![101, 303]),
        (2, "C4:D5,A1:B2", "2", vec![303, 101]),
        (0, "A1:B2", "", vec![101, 505]),
    ].into_iter().enumerate() {
        a.goto_ref_from_dialog(address).unwrap();
        a.print_studio.scope = scope;
        a.dialogs.page_setup.print_range = if page.is_empty() { 0 } else { 2 };
        a.print_studio.page_range_text = page.to_string();
        let (_, eff) = a.current_studio_effective_setup();
        let (_, _, total) = a.cached_preview_layout_and_ops(&eff, 0);
        let preview: Vec<_> = (0..total)
            .map(|n| amount(&a.cached_preview_layout_and_ops(&eff, n).1))
            .collect();
        assert_eq!(preview, expected, "preview {i}");
        let plan = build_native_print_plan(
            &a.wb, 0, scope, &a.print_regions(), a.dialogs.page_setup.print_range,
            0, 1, 1, page, true,
        ).unwrap();
        let native: Vec<_> = NativePrintPageStream::new(&a.wb, plan.sheets)
            .map(|p| amount(&p.unwrap().out))
            .collect();
        let requested = if page.is_empty() { expected } else { vec![101] };
        assert_eq!(native, requested, "native {i}");
        let file = env.path(&format!("joint-{i}.pdf"));
        a.export_pdf_from_studio_to(&file);
        let report = sheetcore::pdf_import::inspect_pdf(
            &std::fs::read(&file).unwrap(), &Default::default(), &Default::default(),
        ).unwrap();
        assert_eq!(report.total_pages, requested.len(), "PDF page count {i}");
        assert_eq!(report.pages.len(), requested.len());
        for (p, wanted) in report.pages.iter().zip(requested) {
            let found: Vec<_> = p.rows.iter().flatten()
                .flat_map(|cell| cell.split(|c: char| !c.is_ascii_digit()))
                .filter_map(|word| word.parse::<u32>().ok())
                .filter(|v| [101, 303, 505].contains(v))
                .collect();
            assert_eq!(found, vec![wanted], "PDF {i} page {}", p.page_index);
        }
        assert_eq!(a.wb.sheet(0).page, original);
    }
}

#[cfg(test)]
mod m5p2b_s_view;

#[cfg(test)]
#[path = "m5p2c_m_printer.rs"]
mod m5p2c_m;

#[cfg(test)]
mod m5p2d_hf;
