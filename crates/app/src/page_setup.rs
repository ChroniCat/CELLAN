use crate::app_state::{PageSetupPickState, PageSetupPickTarget, PageSetupUiState};
use crate::print_studio::{compose_hf_zones, make_header_ctx, split_hf_zones};
use crate::{theme, ui_kit, win_chrome, SheetApp};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::page::{paper_mm, PageSetup, PAPER_SIZES};
use sheetcore::print::header_parts_with_ctx;

const PAGE_SETUP_TAB_ID: &str = "page_setup_active_tab";
const MAX_ROW_1BASED: u32 = 1_048_576;
const MAX_COL_0BASED: u32 = 16_383;

const MARGIN_PRESET_NORMAL: [f32; 6] = [0.7, 0.7, 0.75, 0.75, 0.3, 0.3];
const MARGIN_PRESET_NARROW: [f32; 6] = [0.25, 0.25, 0.75, 0.75, 0.3, 0.3];
const MARGIN_PRESET_WIDE: [f32; 6] = [1.0, 1.0, 1.0, 1.0, 0.5, 0.5];
const MARGIN_PRESET_COMPACT: [f32; 6] = [
    5.0 / 25.4,
    5.0 / 25.4,
    10.0 / 25.4,
    10.0 / 25.4,
    5.0 / 25.4,
    5.0 / 25.4,
];

impl crate::app_state::PageSetupDialogState {
    /// The pages the current range picks out of `total`. `None` when it picks all of them.
    fn printed_pages_label(&self, total: u32) -> Option<String> {
        let page = |n: u32| n.clamp(1, total.max(1));
        let (from, to) = match self.print_range {
            1 => (page(self.preview_page as u32 + 1), page(self.preview_page as u32 + 1)),
            2 => (page(self.print_from.min(self.print_to)), page(self.print_from.max(self.print_to))),
            _ => return None,
        };
        Some(if from == to {
            crate::i18n::format_ui!("只打印第 {} 页", "Prints page {} only", from)
        } else {
            crate::i18n::format_ui!("只打印第 {}–{} 页", "Prints pages {}–{} only", from, to)
        })
    }
}

fn header_presets(en: bool) -> &'static [(&'static str, &'static str)] {
    if en {
        &[
            ("(None)", ""),
            ("Sheet Name (&A)", "&C&A"),
            ("File Name (&F)", "&C&F"),
            ("File Name · Sheet Name", "&L&F&R&A"),
            ("Page 1", "&CPage &P"),
            ("Page 1 of ?", "&CPage &P of &N"),
            ("Confidential · Date · Page", "&LConfidential&C&D&RPage &P"),
            ("Finance Report Header", "&L&F&C&A&RDate: &D"),
            ("File Path & Name", "&L&Z&F"),
        ]
    } else {
        &[
            ("(无)", ""),
            ("工作表名 (&A)", "&C&A"),
            ("文件名 (&F)", "&C&F"),
            ("文件名 · 工作表名", "&L&F&R&A"),
            ("第 1 页", "&C第 &P 页"),
            ("第 1 页，共 ? 页", "&C第 &P 页，共 &N 页"),
            ("机密 · 日期 · 页码", "&L机密&C&D&R第 &P 页"),
            ("财务报表页眉（文件 · 表名 · 日期）", "&L&F&C&A&R制表日期：&D"),
            ("文件路径与文件名", "&L&Z&F"),
        ]
    }
}

fn footer_presets(en: bool) -> &'static [(&'static str, &'static str)] {
    if en {
        &[
            ("(None)", ""),
            ("Page 1", "&CPage &P"),
            ("Page 1 of ?", "&CPage &P of &N"),
            ("1 / ?", "&C&P / &N"),
            ("Sheet Name · Page 1", "&L&A&RPage &P"),
            ("File Name · Page 1 of ?", "&L&F&RPage &P of &N"),
            (
                "Internal Archive Footer",
                "&LInternal Use&CPage &P of &N&R&D &T",
            ),
            ("Date · Time", "&LDate: &D&R&T"),
        ]
    } else {
        &[
            ("(无)", ""),
            ("第 1 页", "&C第 &P 页"),
            ("第 1 页，共 ? 页", "&C第 &P 页，共 &N 页"),
            ("第 1 / ? 页", "&C第 &P / &N 页"),
            ("工作表名 · 第 1 页", "&L&A&R第 &P 页"),
            ("文件名 · 第 1 页，共 ? 页", "&L&F&R第 &P 页，共 &N 页"),
            (
                "财务归档页脚（内部资料 · 页码 · 时间）",
                "&L内部资料&C第 &P 页，共 &N 页&R&D &T",
            ),
            ("制表日期 · 时间", "&L制表日期：&D&R&T"),
        ]
    }
}

pub(crate) fn format_print_area(rect: (u32, u32, u32, u32)) -> String {
    let (r1, c1, r2, c2) = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    format!(
        "${}${}:${}${}",
        sheetcore::model::col_label(c1),
        r1 + 1,
        sheetcore::model::col_label(c2),
        r2 + 1
    )
}

pub(crate) fn format_title_rows(rows: (u32, u32)) -> String {
    let (a, b) = (rows.0.min(rows.1), rows.0.max(rows.1));
    format!("${}:${}", a + 1, b + 1)
}

pub(crate) fn format_title_cols(cols: (u32, u32)) -> String {
    let (a, b) = (cols.0.min(cols.1), cols.0.max(cols.1));
    format!(
        "${}:${}",
        sheetcore::model::col_label(a),
        sheetcore::model::col_label(b)
    )
}

fn strip_sheet_prefix(raw: &str) -> String {
    let tail = match raw.rsplit_once('!') {
        Some((_, t)) => t,
        None => raw,
    };
    tail.trim()
        .replace('：', ":")
        .replace(['$', ' ', '\t', '\u{3000}'], "")
}

fn parse_col_letters(s: &str) -> Option<u32> {
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut col = 0u32;
    for ch in s.chars() {
        let d = ch.to_ascii_uppercase() as u32 - 'A' as u32 + 1;
        col = col.checked_mul(26)?.checked_add(d)?;
    }
    if col == 0 || col - 1 > MAX_COL_0BASED {
        return None;
    }
    Some(col - 1)
}

fn parse_a1_cell(s: &str) -> Option<(u32, u32)> {
    sheetcore::a1::parse_cell(s)
}

fn print_area_on_sheet(
    raw: &str,
    sheet_name: &str,
    en: bool,
) -> Result<Option<(u32, u32, u32, u32)>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let body = if let Some((sheet, body)) = crate::small_dialogs::cell_sheet::split_dv_sheet_ref(raw) {
        let sheet = sheet.trim();
        let named = sheet.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
            .map(|s| s.replace("''", "'"));
        if !sheetcore::path_norm::eq_nfc_case_insensitive(named.as_deref().unwrap_or(sheet), sheet_name)
            || body.contains('!') || body.trim().is_empty()
        {
            return Err(if en { "Enter one range on this sheet" } else { "请仅输入当前工作表上的一个连续区域" }.into());
        }
        body
    } else {
        raw
    };
    let cleaned = strip_sheet_prefix(body);
    let err = || {
        if en {
            "Use A1 range, e.g. A1:H45 or $A$1:$H$45".to_string()
        } else {
            "请输入有效单元格区域，例如 A1:H45 或 $A$1:$H$45".to_string()
        }
    };
    if let Some((a, b)) = cleaned.split_once(':') {
        let pa = parse_a1_cell(a).ok_or_else(err)?;
        let pb = parse_a1_cell(b).ok_or_else(err)?;
        Ok(Some((
            pa.0.min(pb.0),
            pa.1.min(pb.1),
            pa.0.max(pb.0),
            pa.1.max(pb.1),
        )))
    } else {
        let p = parse_a1_cell(&cleaned).ok_or_else(err)?;
        Ok(Some((p.0, p.1, p.0, p.1)))
    }
}

pub(crate) fn parse_title_rows_input(raw: &str, en: bool) -> Result<Option<(u32, u32)>, String> {
    let cleaned = strip_sheet_prefix(raw);
    if cleaned.is_empty() {
        return Ok(None);
    }
    let err = || {
        if en {
            "Use row range, e.g. 1:2 or $1:$2".to_string()
        } else {
            "请输入有效行范围，例如 1:2 或 $1:$2".to_string()
        }
    };
    let parse_row_num = |tok: &str| -> Option<u32> {
        if tok.is_empty() || !tok.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let n: u32 = tok.parse().ok()?;
        (1..=MAX_ROW_1BASED).contains(&n).then(|| n - 1)
    };
    if let Some((a, b)) = cleaned
        .split_once(':')
        .or_else(|| cleaned.split_once('-'))
        .or_else(|| cleaned.split_once('–'))
    {
        if let (Some(ra), Some(rb)) = (parse_row_num(a), parse_row_num(b)) {
            return Ok(Some((ra.min(rb), ra.max(rb))));
        }
        if let (Some(pa), Some(pb)) = (parse_a1_cell(a), parse_a1_cell(b)) {
            return Ok(Some((pa.0.min(pb.0), pa.0.max(pb.0))));
        }
        return Err(err());
    }
    if let Some(r) = parse_row_num(&cleaned) {
        return Ok(Some((r, r)));
    }
    if let Some(p) = parse_a1_cell(&cleaned) {
        return Ok(Some((p.0, p.0)));
    }
    Err(err())
}

pub(crate) fn parse_title_cols_input(raw: &str, en: bool) -> Result<Option<(u32, u32)>, String> {
    let cleaned = strip_sheet_prefix(raw);
    if cleaned.is_empty() {
        return Ok(None);
    }
    let err = || {
        if en {
            "Use column range, e.g. A:B or $A:$B".to_string()
        } else {
            "请输入有效列范围，例如 A:B 或 $A:$B".to_string()
        }
    };
    if let Some((a, b)) = cleaned
        .split_once(':')
        .or_else(|| cleaned.split_once('-'))
        .or_else(|| cleaned.split_once('–'))
    {
        if let (Some(ca), Some(cb)) = (parse_col_letters(a), parse_col_letters(b)) {
            return Ok(Some((ca.min(cb), ca.max(cb))));
        }
        if let (Some(pa), Some(pb)) = (parse_a1_cell(a), parse_a1_cell(b)) {
            return Ok(Some((pa.1.min(pb.1), pa.1.max(pb.1))));
        }
        return Err(err());
    }
    if let Some(c) = parse_col_letters(&cleaned) {
        return Ok(Some((c, c)));
    }
    if let Some(p) = parse_a1_cell(&cleaned) {
        return Ok(Some((p.1, p.1)));
    }
    Err(err())
}

pub(crate) fn parse_col_break_input(raw: &str) -> Option<u32> {
    let cleaned = raw.trim().replace(['$', ' ', '\t'], "");
    if cleaned.is_empty() {
        return None;
    }
    if let Some(c) = parse_col_letters(&cleaned) {
        return Some(c);
    }
    if cleaned.chars().all(|c| c.is_ascii_digit()) {
        let n: u32 = cleaned.parse().ok()?;
        if (1..=MAX_COL_0BASED + 1).contains(&n) {
            return Some(n - 1);
        }
    }
    None
}

fn sync_ui_from_draft(ui: &mut PageSetupUiState, draft: &PageSetup, sel: (u32, u32)) {
    ui.synced = true;
    ui.print_area_text = draft
        .print_area
        .map(format_print_area)
        .unwrap_or_default();
    ui.title_rows_text = draft
        .title_rows
        .map(format_title_rows)
        .unwrap_or_default();
    ui.title_cols_text = draft
        .title_cols
        .map(format_title_cols)
        .unwrap_or_default();
    ui.print_area_err = None;
    ui.title_rows_err = None;
    ui.title_cols_err = None;
    ui.hf_slot = 0;
    ui.hf_active_zone = 1;
    ui.hf_header = split_hf_zones(&draft.header);
    ui.hf_footer = split_hf_zones(&draft.footer);
    ui.hf_first_header = split_hf_zones(&draft.first_header);
    ui.hf_first_footer = split_hf_zones(&draft.first_footer);
    ui.hf_even_header = split_hf_zones(&draft.even_header);
    ui.hf_even_footer = split_hf_zones(&draft.even_footer);
    ui.add_row_break = (sel.0 + 1).max(2);
    ui.add_col_break_text = sheetcore::model::col_label(sel.1.max(1));
}

fn margin_preset_match(margins: [f32; 6]) -> Option<u8> {
    let near = |target: [f32; 6]| (0..4).all(|i| (margins[i] - target[i]).abs() < 0.025);
    if near(MARGIN_PRESET_NORMAL) {
        Some(0)
    } else if near(MARGIN_PRESET_NARROW) {
        Some(1)
    } else if near(MARGIN_PRESET_WIDE) {
        Some(2)
    } else if near(MARGIN_PRESET_COMPACT) {
        Some(3)
    } else {
        None
    }
}

/// Merge only the controls the user actually edited; a concurrent edit to the
/// same setting is a conflict. Manual breaks are one ordered list per axis.
fn merge_page_setup(base: &PageSetup, draft: &PageSetup, live: &PageSetup) -> Option<PageSetup> {
    use crate::confirmation::merge_draft_field;

    if live == base {
        return Some(draft.clone());
    }
    let mut next = live.clone();
    // Treat the ordered union as one setting. Field-wise comparison of its
    // first and subsequent areas can splice two independently edited lists.
    if draft.print_areas() != base.print_areas() {
        if live.print_areas() != base.print_areas() && live.print_areas() != draft.print_areas() {
            return None;
        }
        next.print_area = draft.print_area;
        next.print_area_union.clone_from(&draft.print_area_union);
    }
    macro_rules! fields {
        ($($field:ident),+) => {
            $(if !merge_draft_field(&base.$field, &draft.$field, &mut next.$field) {
                return None;
            })+
        };
    }
    fields!(
        landscape,
        paper,
        scale,
        fit_to_page,
        fit_width,
        fit_height,
        gridlines,
        headings,
        center_h,
        center_v,
        header,
        footer,
        different_first_page,
        first_header,
        first_footer,
        different_odd_even,
        even_header,
        even_footer,
        title_rows,
        title_cols,
        col_breaks,
        row_breaks,
        page_order_over_then_down,
        first_page_number,
        black_and_white,
        draft,
        print_comments,
        print_errors,
        watermark
    );
    for (index, margin) in next.margins.iter_mut().enumerate() {
        if !merge_draft_field(&base.margins[index], &draft.margins[index], margin) {
            return None;
        }
    }
    Some(next)
}

impl SheetApp {
    fn page_setup_pagination_key(
        &self,
        setup: &sheetcore::page::PageSetup,
    ) -> crate::app_state::PageSetupPaginationKey {
        let sheet = self.wb.sheet(self.sheet_idx);
        let objects_fp = crate::print_studio::sheet_print_objects_fingerprint(sheet);
        crate::app_state::PageSetupPaginationKey {
            doc_uid: self.doc_uid,
            sheet_idx: self.sheet_idx,
            sheet_id: sheet.identity,
            doc_gen: self.doc_gen,
            cells: sheet.cell_version().clone(),
            style_rev: sheet.display_style_revision(),
            rows_rev: sheet.rows.revision(),
            cols_rev: sheet.cols.revision(),
            hidden_rows_rev: sheet.hidden_rows.revision(),
            hidden_rows_user_rev: sheet.hidden_rows_user.revision(),
            hidden_cols_rev: sheet.hidden_cols.revision(),
            merges_rev: sheet.merges_revision(),
            objects_fp,
            setup: setup.clone(),
        }
    }

    fn page_setup_pagination_matches(
        &self,
        key: &crate::app_state::PageSetupPaginationKey,
        setup: &sheetcore::page::PageSetup,
    ) -> bool {
        let sheet = self.wb.sheet(self.sheet_idx);
        key.doc_uid == self.doc_uid
            && key.sheet_idx == self.sheet_idx
            && key.sheet_id == sheet.identity
            && key.doc_gen == self.doc_gen
            && key.style_rev == sheet.display_style_revision()
            && key.rows_rev == sheet.rows.revision()
            && key.cols_rev == sheet.cols.revision()
            && key.hidden_rows_rev == sheet.hidden_rows.revision()
            && key.hidden_rows_user_rev == sheet.hidden_rows_user.revision()
            && key.hidden_cols_rev == sheet.hidden_cols.revision()
            && key.merges_rev == sheet.merges_revision()
            && key.cells == *sheet.cell_version()
            && key.objects_fp == crate::print_studio::sheet_print_objects_fingerprint(sheet)
            && key.setup == *setup
    }

    pub(super) fn cached_page_setup_layout(
        &mut self,
        setup: &sheetcore::page::PageSetup,
    ) -> std::sync::Arc<sheetcore::print::Layout> {
        if let Some(cached) = self.dialogs.page_setup.pagination_cache.as_ref()
            && self.page_setup_pagination_matches(&cached.key, setup)
        {
            return cached.layout.clone();
        }
        let key = self.page_setup_pagination_key(setup);
        let layout = std::sync::Arc::new(sheetcore::print::paginate_preview_regions(
            self.wb.sheet(self.sheet_idx),
            setup,
            &[],
        ));
        #[cfg(test)]
        {
            self.dialogs.page_setup.pagination_recompute_count += 1;
        }
        self.dialogs.page_setup.pagination_cache =
            Some(Box::new(crate::app_state::PageSetupPaginationCache {
                key,
                layout: layout.clone(),
            }));
        layout
    }

    fn cached_page_setup_draft_layout(&mut self) -> std::sync::Arc<sheetcore::print::Layout> {
        if let Some(cached) = self.dialogs.page_setup.pagination_cache.as_ref()
            && self.page_setup_pagination_matches(
                &cached.key,
                &self.dialogs.page_setup.page_setup_draft,
            )
        {
            return cached.layout.clone();
        }
        let key = self.page_setup_pagination_key(&self.dialogs.page_setup.page_setup_draft);
        let layout = std::sync::Arc::new(sheetcore::print::paginate_preview_regions(
            self.wb.sheet(self.sheet_idx),
            &self.dialogs.page_setup.page_setup_draft,
            &[],
        ));
        #[cfg(test)]
        {
            self.dialogs.page_setup.pagination_recompute_count += 1;
        }
        self.dialogs.page_setup.pagination_cache =
            Some(Box::new(crate::app_state::PageSetupPaginationCache {
                key,
                layout: layout.clone(),
            }));
        layout
    }

    /// UI-26：打开页面设置。先记快照，取消时完整恢复。
    pub(super) fn open_page_setup(&mut self) {
        if self.dialogs.page_setup.page_setup_open || !self.finish_edit_for_selection_command() {
            return;
        }
        let page = self.wb.sheet(self.sheet_idx).page.clone();
        let sel = self.sel;
        self.dialogs.page_setup.page_setup_sheet = self.wb.sheet(self.sheet_idx).identity;
        if std::env::var("SC_PAGE_LOG").is_ok() {
            eprintln!(
                "[page] landscape={} paper={} fit={} w={} h={} scale={} titles={:?} margins={:?}",
                page.landscape,
                page.paper,
                page.fit_to_page,
                page.fit_width,
                page.fit_height,
                page.scale,
                page.title_rows,
                page.margins
            );
        }
        let keep_cm = self.dialogs.page_setup.ui.margin_unit_cm;
        self.dialogs.page_setup.ui = Box::new(PageSetupUiState {
            baseline: Some(page.clone()),
            margin_unit_cm: keep_cm,
            ..PageSetupUiState::default()
        });
        sync_ui_from_draft(&mut self.dialogs.page_setup.ui, &page, sel);
        self.dialogs.page_setup.page_setup_draft = page;
        self.dialogs.page_setup.pagination_cache = None;
        self.dialogs.page_setup.page_setup_open = true;
        if !self.print_studio.printers_requested {
            self.refresh_printers();
        }
        if self.dialogs.page_setup.print_range == 2 {
            let eff_page = sheetcore::print::effective_page_setup(&self.wb, self.sheet_idx);
            let total = self.cached_page_setup_layout(&eff_page).total_pages().max(1) as u32;
            let ps = &mut self.dialogs.page_setup;
            ps.print_from = ps.print_from.clamp(1, total);
            ps.print_to = ps.print_to.clamp(ps.print_from, total);
        }
    }

    /// Only an accepted page setup becomes eligible for saving.
    /// Returns `Ok(true)` when committed, `Ok(false)` when unchanged, `Err(())` when rejected.
    pub(super) fn apply_page_setup_draft(&mut self) -> Result<bool, ()> {
        let si = self.sheet_idx;
        let Some(before) = self.wb.capture_page_setup(si) else {
            return Ok(false);
        };
        let dialog = &self.dialogs.page_setup;
        let Some(draft) = merge_page_setup(
            dialog.ui.baseline.as_ref().unwrap_or(&before),
            &dialog.page_setup_draft,
            &before,
        ) else {
            self.set_status_warn(crate::i18n::pick(
                "同一页面设置已被修改，未应用草稿。请取消后重新核对。",
                "This page setting changed. Your draft was not applied. Cancel and review.",
            ));
            return Err(());
        };
        if before == draft {
            return Ok(false);
        }
        self.commit_peer_eq_meta(
            si,
            "页面设置",
            sheetcore::sync::SheetMetaKind::PageSetup {
                before: Box::new(before),
                after: Box::new(draft),
            },
        )
        .map(|_| true)
        .map_err(|_| ())
    }

    pub(super) fn cancel_page_setup(&mut self) {
        let old_sheet_id = self.dialogs.page_setup.page_setup_sheet;
        if let Some(pick) = self.dialogs.page_setup.ui.picking.take() {
            self.restore_grid_selection_in(pick.original, old_sheet_id);
        }
        self.dialogs.page_setup.ui.synced = false;
        self.dialogs.page_setup.page_setup_open = false;
        self.dialogs.page_setup.pagination_cache = None;
        self.status = crate::i18n::pick("已取消页面设置", "Page Setup canceled").into();
    }

    /// 系统打印机列表：使用 Win32 `winspool.drv` 原生接口在后台异步快速枚举，不阻塞界面线程，不拉起 PowerShell。
    pub(super) fn refresh_printers(&mut self) {
        #[cfg(test)]
        if self.print_studio.preview_test_print_calls.is_some() {
            self.print_studio.printers_requested = true;
            return;
        }
        if self.app.bg_printers_rx.is_some() {
            return;
        }
        self.print_studio.printers_requested = true;
        let (tx, rx) = std::sync::mpsc::channel();
        self.app.bg_printers_rx = Some(rx);
        crate::bg_gate::spawn_named("cellan-page-setup", move || {
            let (list, def) = win_chrome::enumerate_printers_fast();
            let def_opt = (!def.is_empty()).then_some(def);
            let _ = tx.send((list, def_opt));
        });
    }

    /// WPS/Excel 风格折起式区域拾取浮条（允许直接在工作表拖选打印区域 / 顶端标题行 / 左侧标题列）
    fn draw_page_setup_pick_bar(&mut self, ctx: &egui::Context, tab_id: egui::Id) {
        let Some(mut pick) = self.dialogs.page_setup.ui.picking.take() else {
            return;
        };
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let pal = theme::palette();
        let sr = self.sel_rect();
        let (title, hint, preview_text) = match pick.target {
            PageSetupPickTarget::PrintArea => (
                tr("拾取打印区域", "Select Print Area"),
                tr(
                    "请在表格中拖选打印区域，松开鼠标自动回填到页面设置",
                    "Drag to select the print area on the sheet; release to fill automatically",
                ),
                format_print_area(sr),
            ),
            PageSetupPickTarget::TitleRows => (
                tr("拾取顶端标题行", "Select Rows to Repeat at Top"),
                tr(
                    "请在表格中点击或拖选要每页重复的标题行，松开鼠标自动回填",
                    "Click or drag the title rows to repeat on every page; release to fill",
                ),
                format_title_rows((sr.0, sr.2)),
            ),
            PageSetupPickTarget::TitleCols => (
                tr("拾取左侧标题列", "Select Columns to Repeat at Left"),
                tr(
                    "请在表格中点击或拖选要每页重复的标题列，松开鼠标自动回填",
                    "Click or drag the title columns to repeat on every page; release to fill",
                ),
                format_title_cols((sr.1, sr.3)),
            ),
        };

        let mut bar_open = true;
        let mut finish_btn = false;
        let mut cancel_pick = false;
        let bar_out = ui_kit::window(ctx, title, if en { 480.0_f32 } else { 448.0_f32 })
            .collapsible(false)
            .resizable(false)
            .block_background(false)
            .scrollable(false)
            .anchor(Align2::CENTER_TOP, [0.0, 96.0])
            .open(&mut bar_open)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(hint)
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    page_setup_value_pill(ui, &preview_text, pal, true);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                            cancel_pick = true;
                        }
                        if ui_kit::primary_button(ui, tr("完成拾取", "Done")).clicked() {
                            finish_btn = true;
                        }
                    });
                });
            });
        let bar_rect = bar_out.map(|r| r.response.rect);
        let over_bar = ctx
            .input(|i| i.pointer.latest_pos())
            .is_some_and(|p| bar_rect.is_some_and(|r| r.contains(p)));
        let now = ctx.input(|i| i.time);
        // Only a drag started in this sheet's grid (including its row/column
        // headers) can finish a pick. Scrollbars, ribbon and tabs are outside.
        if now > pick.pick_time && ctx.input(|i| i.pointer.primary_pressed()) {
            let origin = ctx.input(|i| i.pointer.press_origin().or(i.pointer.latest_pos()));
            pick.saw_grid_press = origin.is_some_and(|p| {
                !bar_rect.is_some_and(|r| r.contains(p))
                    && self.interaction.last_grid_hit.as_ref().is_some_and(|grid| {
                        grid.doc_uid == self.doc_uid
                            && grid.sheet_idx == self.sheet_idx
                            && grid.rect.contains(p)
                    })
            });
        }
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if cancel_pick || !bar_open || esc {
            self.restore_grid_selection(pick.original);
            ctx.data_mut(|d| d.insert_temp(tab_id, pick.return_tab));
            return;
        }
        let released = now > pick.pick_time && ctx.input(|i| i.pointer.primary_released());
        let grid_release = released && std::mem::take(&mut pick.saw_grid_press);
        if finish_btn || (grid_release && !over_bar) {
            match pick.target {
                PageSetupPickTarget::PrintArea => {
                    self.dialogs
                        .page_setup
                        .page_setup_draft
                        .replace_print_area(Some(sr));
                    self.dialogs.page_setup.ui.print_area_text = format_print_area(sr);
                    self.dialogs.page_setup.ui.print_area_err = None;
                }
                PageSetupPickTarget::TitleRows => {
                    self.dialogs.page_setup.page_setup_draft.title_rows = Some((sr.0, sr.2));
                    self.dialogs.page_setup.ui.title_rows_text = format_title_rows((sr.0, sr.2));
                    self.dialogs.page_setup.ui.title_rows_err = None;
                }
                PageSetupPickTarget::TitleCols => {
                    self.dialogs.page_setup.page_setup_draft.title_cols = Some((sr.1, sr.3));
                    self.dialogs.page_setup.ui.title_cols_text = format_title_cols((sr.1, sr.3));
                    self.dialogs.page_setup.ui.title_cols_err = None;
                }
            }
            self.restore_grid_selection(pick.original);
            ctx.data_mut(|d| d.insert_temp(tab_id, pick.return_tab));
            return;
        }
        self.dialogs.page_setup.ui.picking = Some(pick);
    }

    /// Preview the draft while the workbook continues saving committed edits.
    pub(super) fn page_setup_dialog(&mut self, ctx: &egui::Context) {
        if !self.dialogs.page_setup.page_setup_open {
            return;
        }
        let tab_id = egui::Id::new(PAGE_SETUP_TAB_ID);
        if self.wb.sheet(self.sheet_idx).identity != self.dialogs.page_setup.page_setup_sheet {
            let old_sheet_id = self.dialogs.page_setup.page_setup_sheet;
            if let Some(pick) = self.dialogs.page_setup.ui.picking.take() {
                self.restore_grid_selection_in(pick.original, old_sheet_id);
            }
            self.dialogs.page_setup.ui.synced = false;
            self.dialogs.page_setup.page_setup_open = false;
            self.dialogs.page_setup.pagination_cache = None;
            ctx.data_mut(|d| d.remove::<u8>(tab_id));
            return;
        }
        if self.dialogs.page_setup.ui.picking.is_some() {
            self.draw_page_setup_pick_bar(ctx, tab_id);
            return;
        }
        if !self.dialogs.page_setup.ui.synced {
            let sel = self.sel;
            let ps = &mut self.dialogs.page_setup;
            sync_ui_from_draft(&mut ps.ui, &ps.page_setup_draft, sel);
        }

        let sel = self.sel;
        let sel_rect = self.sel_rect();
        let used_bounds = self.wb.sheet(self.sheet_idx).used_bounds();
        let hctx = make_header_ctx(&self.wb, self.sheet_idx);
        let layout = self.cached_page_setup_draft_layout();
        let total_pages = layout.total_pages().max(1) as u32;
        let eff_scale_pct = (layout.scale * 100.0).round();
        let (print_w_mm, print_h_mm) = {
            let (pw_pt, ph_pt) = layout.printable;
            (pw_pt * 25.4 / 72.0, ph_pt * 25.4 / 72.0)
        };

        let mut open = true;
        let mut ok = false;
        let mut cancel = false;
        let mut do_print = false;
        let mut do_export = false;
        let mut do_open_preview = false;
        let mut do_refresh_printers = false;
        let mut start_pick: Option<PageSetupPickTarget> = None;

        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let pal = theme::palette();
        let win_w = if en { 696.0_f32 } else { 656.0_f32 };
        let in_preview = self.dialogs.page_setup.print_preview;

        {
            let ps = &mut self.dialogs.page_setup;
            ui_kit::window(ctx, tr("页面设置", "Page Setup"), win_w)
                .open(&mut open)
                .resizable(false)
                .collapsible(false)
                .scrollable(false)
                .show(ctx, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    let mut tab = ctx
                        .data(|d| d.get_temp::<u8>(tab_id))
                        .unwrap_or(0)
                        .min(3);
                    ui_kit::dialog_tabs(
                        ui,
                        &mut tab,
                        &[
                            tr("页面", "Page"),
                            tr("页边距", "Margins"),
                            tr("页眉/页脚", "Header/Footer"),
                            tr("工作表", "Sheet"),
                        ],
                    );
                    ctx.data_mut(|d| d.insert_temp(tab_id, tab));

                    // 极矮窗口下摘要随正文滚动。窄屏的输出操作也进入正文，保留固定的恢复、取消和确定。
                    let short = ui.available_height() < 214.0;
                    let narrow = !in_preview && ui.available_width() < if en { 600.0 } else { 564.0 };
                    let summary = |ui: &mut egui::Ui, ps: &crate::app_state::PageSetupDialogState| {
                        egui::Frame::NONE
                            .fill(pal.surface_subtle())
                            .stroke(Stroke::new(1.0_f32, pal.card_border))
                            .corner_radius(6.0)
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(if en {
                                            format!(
                                                "{total_pages} page(s) · Scale {eff_scale_pct:.0}% · {} {}",
                                                ps.page_setup_draft.paper_label(),
                                                if ps.page_setup_draft.landscape {
                                                    "Landscape"
                                                } else {
                                                    "Portrait"
                                                }
                                            )
                                        } else {
                                            format!(
                                                "预计共 {total_pages} 页 · 实际缩放 {eff_scale_pct:.0}% · {} {}",
                                                ps.page_setup_draft.paper_label(),
                                                if ps.page_setup_draft.landscape { "横向" } else { "纵向" }
                                            )
                                        })
                                        .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL))
                                        .color(pal.accent),
                                    );
                                    // The range is chosen on the last tab and kept from the preview.
                                    if let Some(range) = (!in_preview).then(|| ps.printed_pages_label(total_pages)).flatten() {
                                        ui.label(egui::RichText::new(range).size(11.0).color(pal.warn_fg));
                                    }
                                    if layout.scale < 0.65 {
                                        ui.label(
                                            egui::RichText::new(tr("字号偏小", "Small text"))
                                                .size(11.0)
                                                .color(pal.warn_fg),
                                        );
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(if en {
                                                    format!(
                                                        "Printable {:.0}×{:.0} mm",
                                                        print_w_mm, print_h_mm
                                                    )
                                                } else {
                                                    format!(
                                                        "可用版心 {:.0}×{:.0} mm",
                                                        print_w_mm, print_h_mm
                                                    )
                                                })
                                                .size(11.0)
                                                .color(pal.text_weak),
                                            );
                                        },
                                    );
                                });
                            });
                    };
                    if !short {
                        summary(ui, ps);
                    }
                    let invalid = |ps: &crate::app_state::PageSetupDialogState| {
                        ps.ui.print_area_err.is_some() || ps.ui.title_rows_err.is_some() || ps.ui.title_cols_err.is_some()
                    };
                    let mut ok_left = false;
                    let mut print_actions = |ui: &mut egui::Ui, has_validation_err: bool| {
                        if !in_preview {
                            let prev_resp = ui
                                .add_enabled_ui(!has_validation_err, |ui| {
                                    ui_kit::secondary_button(ui, tr("打印预览", "Print Preview"))
                                })
                                .inner;
                            if !has_validation_err && prev_resp.clicked() {
                                do_open_preview = true;
                                ok_left = true;
                            }
                            let prn_resp = ui
                                .add_enabled_ui(!has_validation_err, |ui| {
                                    ui_kit::secondary_button(ui, tr("打印…", "Print…"))
                                })
                                .inner;
                            if !has_validation_err && prn_resp.clicked() {
                                do_print = true;
                                ok_left = true;
                            }
                        }
                        let pdf_resp = ui
                            .add_enabled_ui(!has_validation_err, |ui| {
                                ui_kit::secondary_button(ui, tr("导出 PDF…", "Export PDF…"))
                            })
                            .inner;
                        if !has_validation_err && pdf_resp.clicked() {
                            do_export = true;
                            ok_left = true;
                        }
                    };

                    // Reserve the action row, separator and spacing after the actual tab/summary heights.
                    let body_max_h = (ui.available_height() - 72.0).clamp(1.0, 448.0);
                    ui.scope(|ui| {
                        let orig_widgets = ui.visuals().widgets.clone();
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::both()
                            .id_salt("page_setup_scroll")
                            .max_height(body_max_h)
                            .min_scrolled_width(0.0)
                            .min_scrolled_height(0.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.visuals_mut().widgets = orig_widgets;
                                ui.set_min_height(324.0_f32.min(body_max_h));
                                ui.spacing_mut().item_spacing.y = 8.0;
                                if short {
                                    summary(ui, ps);
                                }
                                match tab {
                                    // ==================== 0. 页面（WPS 风格） ====================
                                    0 => {
                                        draw_page_tab(ui, &mut ps.page_setup_draft, pal, en);
                                    }
                                    // ==================== 1. 页边距（WPS 十字示意图） ====================
                                    1 => {
                                        draw_margins_tab(
                                            ui,
                                            &mut ps.page_setup_draft,
                                            &mut ps.ui,
                                            pal,
                                            en,
                                        );
                                    }
                                    // ==================== 2. 页眉/页脚（WPS 预设 + 三区可视化） ====================
                                    2 => {
                                        draw_header_footer_tab(
                                            ui,
                                            &mut ps.page_setup_draft,
                                            &mut ps.ui,
                                            &hctx,
                                            total_pages as usize,
                                            pal,
                                            en,
                                        );
                                    }
                                    // ==================== 3. 工作表（WPS 可编辑区域/标题 + 顺序图示 + 分页符） ====================
                                    _ => {
                                        draw_sheet_tab(
                                            ui,
                                            &hctx.sheet_name,
                                            &mut ps.page_setup_draft,
                                            &mut ps.ui,
                                            sel,
                                            sel_rect,
                                            used_bounds,
                                            in_preview,
                                            &ps.page_setup_printers,
                                            &mut ps.page_setup_printer,
                                            &mut ps.print_copies,
                                            &mut ps.print_range,
                                            &mut ps.print_from,
                                            &mut ps.print_to,
                                            total_pages,
                                            &mut do_refresh_printers,
                                            &mut start_pick,
                                            pal,
                                            en,
                                        );
                                    }
                                }
                                if narrow {
                                    ui.horizontal_wrapped(|ui| print_actions(ui, invalid(ps)));
                                }
                                ui_kit::scroll_to_focused_control(ui);
                            });
                    });

                    let has_validation_err = invalid(ps);
                    ui_kit::footer_split(
                        ui,
                        |ui| {
                            if ui_kit::secondary_button(ui, tr("恢复默认", "Reset"))
                                .on_hover_text(tr(
                                    "将本工作表页面设置草稿恢复为 A4 纵向默认配置（点取消可撤销）",
                                    "Reset draft page setup to A4 Portrait defaults",
                                ))
                                .clicked()
                            {
                                ps.page_setup_draft = PageSetup::default();
                                sync_ui_from_draft(&mut ps.ui, &ps.page_setup_draft, sel);
                            }
                            if !narrow {
                                print_actions(ui, has_validation_err);
                            }
                        },
                        |ui| {
                            if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                                cancel = true;
                            }
                            let ok_out = ui.add_enabled_ui(!has_validation_err, |ui| {
                                ui_kit::primary_button(ui, tr("确定", "OK"))
                            });
                            if has_validation_err {
                                ok_out.response.on_disabled_hover_text(tr(
                                    "请先修正「工作表」页签中标红的区域格式",
                                    "Fix the highlighted range error on the Sheet tab first",
                                ));
                            } else if ok_out.inner.clicked() {
                                ok = true;
                            }
                        },
                    );
                    ok |= ok_left;
                });
        }

        if do_refresh_printers {
            self.dialogs.page_setup.page_setup_printers.clear();
            self.refresh_printers();
        }
        if let Some(target) = start_pick {
            self.dialogs.page_setup.ui.picking = Some(PageSetupPickState {
                target,
                original: crate::cell_edit::GridSelection::capture(self),
                pick_time: ctx.input(|i| i.time),
                saw_grid_press: false,
                return_tab: 3,
            });
            return;
        }
        if ok {
            let Ok(changed) = self.apply_page_setup_draft() else {
                // Keep both the draft and the rejection message.
                return;
            };
            self.dialogs.page_setup.page_setup_open = false;
            self.dialogs.page_setup.ui.synced = false;
            self.dialogs.page_setup.ui.picking = None;
            self.dialogs.page_setup.pagination_cache = None;
            ctx.data_mut(|d| d.remove::<u8>(tab_id));
            if changed {
                self.status = tr("页面设置已应用", "Page Setup applied").into();
            }
            if do_open_preview {
                self.dialogs.page_setup.preview_page = 0;
                self.dialogs.page_setup.print_preview = true;
            }
            if do_export {
                if in_preview {
                    self.export_pdf_from_studio_dialog();
                } else {
                    self.export_pdf_dialog();
                }
            }
            if do_print {
                if in_preview {
                    self.print_to_printer();
                } else {
                    self.print_sheet_native();
                }
            }
        } else if cancel || !open {
            ctx.data_mut(|d| d.remove::<u8>(tab_id));
            self.cancel_page_setup();
        }
    }

    /// 页眉和页脚
    pub(super) fn header_footer_dialog(&mut self, ctx: &egui::Context) {
        self.draw_modern_header_footer_dialog(ctx);
    }
}

// ============================================================================
// Tab 0: 页面（WPS 方向图示卡片 + 一键缩放预设 + 精确缩放/适应 + 纸张 + 起始页码）
// ============================================================================

fn draw_page_tab(ui: &mut egui::Ui, draft: &mut PageSetup, pal: theme::ThemePalette, en: bool) {
    let tr = crate::i18n::pick;
    let (base_w, base_h) = paper_mm(draft.paper);

    // 1. 页面方向（WPS 可视化双卡片）
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui_kit::dialog_section_title(ui, tr("方向", "Orientation"));
        ui.add_space(6.0);
        let card_w = ((ui.available_width() - 10.0) * 0.5).max(160.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let p_sub = format!("{base_w:.0} × {base_h:.0} mm");
            if paint_orientation_card(
                ui,
                "ps_orient_portrait",
                card_w,
                !draft.landscape,
                false,
                tr("纵向", "Portrait"),
                &p_sub,
                pal,
            )
            .clicked()
            {
                draft.landscape = false;
            }
            let l_sub = format!("{base_h:.0} × {base_w:.0} mm");
            if paint_orientation_card(
                ui,
                "ps_orient_landscape",
                card_w,
                draft.landscape,
                true,
                tr("横向", "Landscape"),
                &l_sub,
                pal,
            )
            .clicked()
            {
                draft.landscape = true;
            }
        });
    });

    // 2. 缩放（WPS 快捷预设 + 比例 / 调整为 N 页宽 × M 页高）
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.0;
        ui_kit::dialog_section_title(ui, tr("缩放", "Scaling"));
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            ui.label(
                egui::RichText::new(tr("快捷适应：", "Quick fit:"))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            let is_100 = !draft.fit_to_page && draft.scale == 100;
            let is_fit_cols = draft.fit_to_page && draft.fit_width == 1 && draft.fit_height == 0;
            let is_fit_rows = draft.fit_to_page && draft.fit_width == 0 && draft.fit_height == 1;
            let is_fit_one = draft.fit_to_page && draft.fit_width == 1 && draft.fit_height == 1;
            if ui_kit::dialog_chip(ui, is_100, tr("无缩放 (100%)", "Actual (100%)"), false, 22.0, "")
                .clicked()
            {
                draft.fit_to_page = false;
                draft.scale = 100;
            }
            if ui_kit::dialog_chip(
                ui,
                is_fit_cols,
                tr("所有列在一页", "All Columns 1 Page"),
                false,
                22.0,
                "",
            )
            .clicked()
            {
                draft.fit_to_page = true;
                draft.fit_width = 1;
                draft.fit_height = 0;
            }
            if ui_kit::dialog_chip(
                ui,
                is_fit_rows,
                tr("所有行在一页", "All Rows 1 Page"),
                false,
                22.0,
                "",
            )
            .clicked()
            {
                draft.fit_to_page = true;
                draft.fit_width = 0;
                draft.fit_height = 1;
            }
            if ui_kit::dialog_chip(
                ui,
                is_fit_one,
                tr("整表缩为一页 (1×1)", "Fit Sheet (1×1)"),
                false,
                22.0,
                "",
            )
            .clicked()
            {
                draft.fit_to_page = true;
                draft.fit_width = 1;
                draft.fit_height = 1;
            }
        });

        ui.horizontal_wrapped(|ui| {
            ui.radio_value(
                &mut draft.fit_to_page,
                false,
                tr("缩放比例，正常尺寸的", "Adjust to"),
            );
            ui.add_enabled_ui(!draft.fit_to_page, |ui| {
                let mut scale = draft.scale as f64;
                if ui_kit::spin(ui, &mut scale, 10.0, 400.0, 5.0, 78.0) {
                    draft.scale = scale.round().clamp(10.0, 400.0) as u16;
                }
                ui.label("%");
                for pct in [75u16, 85, 100, 120] {
                    let lbl = format!("{pct}%");
                    if ui_kit::dialog_chip(
                        ui,
                        !draft.fit_to_page && draft.scale == pct,
                        &lbl,
                        false,
                        21.0,
                        "",
                    )
                    .clicked()
                    {
                        draft.fit_to_page = false;
                        draft.scale = pct;
                    }
                }
            });
        });

        ui.horizontal_wrapped(|ui| {
            let was_fit = draft.fit_to_page;
            if ui
                .radio_value(&mut draft.fit_to_page, true, tr("调整为", "Fit to"))
                .changed()
                && !was_fit
                && draft.fit_width == 0
                && draft.fit_height == 0
            {
                // 学习 WPS / Excel：切入「调整为」时默认 1 页宽 × 1 页高，避免 0×0 看似无效。
                draft.fit_width = 1;
                draft.fit_height = 1;
            }
            ui.add_enabled_ui(draft.fit_to_page, |ui| {
                let w_auto = draft.fit_width == 0;
                if ui_kit::dialog_chip(ui, w_auto, tr("自动", "Auto"), false, 22.0, "")
                    .on_hover_text(tr("页宽不限（自动分页）", "Auto page width"))
                    .clicked()
                {
                    draft.fit_width = if w_auto { 1 } else { 0 };
                }
                ui.add_enabled_ui(!w_auto, |ui| {
                    let mut fw = draft.fit_width.max(1) as f64;
                    if ui_kit::spin(ui, &mut fw, 1.0, 999.0, 1.0, 64.0) {
                        draft.fit_width = fw.round().clamp(1.0, 999.0) as u16;
                    }
                });
                ui.label(tr("页宽", "wide"));
                ui.label("×");
                let h_auto = draft.fit_height == 0;
                if ui_kit::dialog_chip(ui, h_auto, tr("自动", "Auto"), false, 22.0, "")
                    .on_hover_text(tr("页高不限（自动分页）", "Auto page height"))
                    .clicked()
                {
                    draft.fit_height = if h_auto { 1 } else { 0 };
                }
                ui.add_enabled_ui(!h_auto, |ui| {
                    let mut fh = draft.fit_height.max(1) as f64;
                    if ui_kit::spin(ui, &mut fh, 1.0, 999.0, 1.0, 64.0) {
                        draft.fit_height = fh.round().clamp(1.0, 999.0) as u16;
                    }
                });
                ui.label(tr("页高", "tall"));
            });
        });
        if draft.fit_to_page && draft.fit_width == 0 && draft.fit_height == 0 {
            ui.label(
                egui::RichText::new(tr(
                    "提示：页宽与页高均为「自动」时按 100% 原始尺寸分页。",
                    "Note: Both width and height set to Auto paginates at 100%.",
                ))
                .size(11.0)
                .color(pal.text_weak),
            );
        }
    });

    // 3. 纸张大小与起始页码（WPS 标准项）
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui_kit::dialog_section_title(ui, tr("纸张与页码", "Paper & Page Numbering"));
        ui.add_space(6.0);
        egui::Grid::new("ps_paper_grid")
            .num_columns(2)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(tr("纸张大小：", "Paper size:"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let paper_cur = PAPER_SIZES
                    .iter()
                    .find(|&&(c, _)| c == draft.paper)
                    .map(|&(_, nm)| nm)
                    .unwrap_or_else(|| draft.paper_label());
                let _ = ui_kit::combo_box_custom(
                    ui,
                    "page_paper",
                    paper_cur,
                    248.0,
                    |ui, close| {
                        for &(code, name) in PAPER_SIZES {
                            if ui_kit::combo_option_row(ui, name, draft.paper == code, 236.0)
                                .clicked()
                            {
                                draft.paper = code;
                                *close = true;
                            }
                        }
                    },
                );
                ui.end_row();

                ui.label(
                    egui::RichText::new(tr("起始页码：", "First page number:"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                ui.horizontal(|ui| {
                    let is_custom = draft.first_page_number.is_some();
                    if let Some(custom) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(is_custom),
                        &[
                            (false, tr("自动（从 1 开始）", "Auto (Start at 1)")),
                            (true, tr("自定义", "Custom")),
                        ],
                    ) {
                        draft.first_page_number = if custom { Some(1) } else { None };
                    }
                    if let Some(ref mut fpn) = draft.first_page_number {
                        let mut n = (*fpn).max(1) as f64;
                        if ui_kit::spin(ui, &mut n, 1.0, 9999.0, 1.0, 74.0) {
                            *fpn = n.round().clamp(1.0, 9999.0) as u32;
                        }
                        ui.label(
                            egui::RichText::new(if en {
                                format!("(&P starts at {fpn})")
                            } else {
                                format!("（&P 从第 {fpn} 页起）")
                            })
                            .size(11.0)
                            .color(pal.text_weak),
                        );
                    }
                });
                ui.end_row();
            });
    });
}

// ============================================================================
// Tab 1: 页边距（WPS 预设 + mm/cm 切换 + 十字环绕实时示意图 + 居中方式）
// ============================================================================

fn draw_margins_tab(
    ui: &mut egui::Ui,
    draft: &mut PageSetup,
    ui_st: &mut PageSetupUiState,
    pal: theme::ThemePalette,
    en: bool,
) {
    let tr = crate::i18n::pick;
    let cm = ui_st.margin_unit_cm;
    let unit_lbl = if cm { "cm" } else { "mm" };

    // 1. 预设与单位栏
    ui_kit::dialog_card_frame(pal)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(tr("边距预设：", "Presets:"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let active_preset = margin_preset_match(draft.margins);
                if let Some(picked) = ui_kit::dialog_segmented_pills(
                    ui,
                    active_preset,
                    &[
                        (0u8, tr("常规", "Normal")),
                        (1, tr("窄", "Narrow")),
                        (2, tr("宽", "Wide")),
                        (3, tr("极窄", "Compact")),
                    ],
                ) {
                    draft.margins = match picked {
                        1 => MARGIN_PRESET_NARROW,
                        2 => MARGIN_PRESET_WIDE,
                        3 => MARGIN_PRESET_COMPACT,
                        _ => MARGIN_PRESET_NORMAL,
                    };
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(use_cm) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(cm),
                        &[(false, tr("毫米 mm", "mm")), (true, tr("厘米 cm", "cm"))],
                    ) {
                        ui_st.margin_unit_cm = use_cm;
                    }
                });
            });
        });

    // 辅助：单个页边距步进项（仅在用户主动改动时写回 inches，避免毫米/厘米往返漂移）
    let margin_field = |ui: &mut egui::Ui, draft: &mut PageSetup, idx: usize, label: &str, max_mm: f64| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(
                egui::RichText::new(label)
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            let factor = if cm { 2.54_f64 } else { 25.4_f64 };
            let prec = if cm { 100.0_f64 } else { 10.0_f64 };
            let step = if cm { 0.1_f64 } else { 1.0_f64 };
            let max_v = if cm { max_mm / 10.0 } else { max_mm };
            let mut val = (f64::from(draft.margins[idx]) * factor * prec).round() / prec;
            if ui_kit::spin(ui, &mut val, 0.0, max_v, step, 68.0) {
                draft.margins[idx] = (val / factor) as f32;
            }
            ui.label(
                egui::RichText::new(unit_lbl)
                    .size(11.0)
                    .color(pal.text_muted),
            );
        });
    };

    // 2. WPS 十字环绕布局（上/页眉在顶，左/右在两侧，中间为实时比例纸面，下/页脚在底）
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 8.0;

        // 顶部行：上边距 + 页眉
        let avail_w = ui.available_width();
        ui.horizontal(|ui| {
            let top_pair_w = 290.0_f32;
            let pad = ((avail_w - top_pair_w) * 0.5).max(0.0);
            if pad > 0.5 {
                ui.add_space(pad);
            }
            margin_field(ui, draft, 2, tr("上：", "Top:"), 120.0);
            ui.add_space(16.0);
            margin_field(ui, draft, 4, tr("页眉：", "Header:"), 60.0);
        });

        // 中部三栏：左 | 比例纸张预览 | 右
        let side_w = 148.0_f32;
        let center_w = (avail_w - side_w * 2.0 - 16.0).max(180.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.allocate_ui_with_layout(
                Vec2::new(side_w, 146.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    margin_field(ui, draft, 0, tr("左：", "Left:"), 120.0);
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(center_w, 146.0),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    paint_page_margin_preview(ui, draft, center_w, 146.0, pal);
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(side_w, 146.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    margin_field(ui, draft, 1, tr("右：", "Right:"), 120.0);
                },
            );
        });

        // 底部行：下边距 + 页脚
        ui.horizontal(|ui| {
            let bot_pair_w = 290.0_f32;
            let pad = ((avail_w - bot_pair_w) * 0.5).max(0.0);
            if pad > 0.5 {
                ui.add_space(pad);
            }
            margin_field(ui, draft, 3, tr("下：", "Bottom:"), 120.0);
            ui.add_space(16.0);
            margin_field(ui, draft, 5, tr("页脚：", "Footer:"), 60.0);
        });

        // 页边距冲突智能提醒（防页眉/页脚与正文重叠或左右边距挤压过窄）
        let (mut pw_mm, mut ph_mm) = paper_mm(draft.paper);
        if draft.landscape {
            std::mem::swap(&mut pw_mm, &mut ph_mm);
        }
        let mut warns: Vec<&str> = Vec::new();
        if (!draft.header.is_empty()
            || (draft.different_first_page && !draft.first_header.is_empty())
            || (draft.different_odd_even && !draft.even_header.is_empty()))
            && draft.margins[4] >= draft.margins[2]
        {
            warns.push(tr(
                "页眉边距大于或等于上边距，打印时页眉可能与正文重叠。",
                "Header margin is >= Top margin; header text may overlap content.",
            ));
        }
        if (!draft.footer.is_empty()
            || (draft.different_first_page && !draft.first_footer.is_empty())
            || (draft.different_odd_even && !draft.even_footer.is_empty()))
            && draft.margins[5] >= draft.margins[3]
        {
            warns.push(tr(
                "页脚边距大于或等于下边距，打印时页脚可能与正文重叠。",
                "Footer margin is >= Bottom margin; footer text may overlap content.",
            ));
        }
        if (draft.margins[0] + draft.margins[1]) * 25.4 > pw_mm - 25.4
            || (draft.margins[2] + draft.margins[3]) * 25.4 > ph_mm - 25.4
        {
            warns.push(tr(
                "页边距过大，可打印区域已缩至最小安全宽度。",
                "Margins are very large; printable area has been clamped to minimum.",
            ));
        }
        for w in warns {
            ui.label(egui::RichText::new(w).size(11.0).color(pal.warn_fg));
        }
    });

    // 3. 居中方式
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(tr("居中方式：", "Center on page:"))
                    .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL))
                    .color(pal.text),
            );
            ui.add_space(6.0);
            ui.checkbox(&mut draft.center_h, tr("水平居中", "Horizontally"));
            ui.add_space(12.0);
            ui.checkbox(&mut draft.center_v, tr("垂直居中", "Vertically"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(if en {
                        "Preview updates live above"
                    } else {
                        "上方示意图实时反映居中效果"
                    })
                    .size(11.0)
                    .color(pal.text_muted),
                );
            });
        });
    });
}

// ============================================================================
// Tab 2: 页眉/页脚（WPS 预设下拉 + 仿真纸面预览 + 首页/奇偶页 + 三区可视化编辑）
// ============================================================================

fn draw_header_footer_tab(
    ui: &mut egui::Ui,
    draft: &mut PageSetup,
    ui_st: &mut PageSetupUiState,
    hctx: &sheetcore::print::HeaderContext,
    total_pages: usize,
    pal: theme::ThemePalette,
    en: bool,
) {
    let tr = crate::i18n::pick;

    // 1. 差异模式与页签切换 + 一键套用
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(
                &mut draft.different_odd_even,
                tr("奇偶页不同", "Different Odd & Even"),
            );
            ui.checkbox(
                &mut draft.different_first_page,
                tr("首页不同", "Different First Page"),
            );
            if !draft.different_first_page && ui_st.hf_slot == 1 {
                ui_st.hf_slot = 0;
            }
            if !draft.different_odd_even && ui_st.hf_slot == 2 {
                ui_st.hf_slot = 0;
            }
            if draft.different_first_page || draft.different_odd_even {
                ui.separator();
                let mut slots: Vec<(u8, &str)> = Vec::with_capacity(3);
                slots.push((
                    0,
                    if draft.different_odd_even {
                        tr("奇数页", "Odd Pages")
                    } else {
                        tr("常规页", "Regular")
                    },
                ));
                if draft.different_first_page {
                    slots.push((1, tr("首页", "First Page")));
                }
                if draft.different_odd_even {
                    slots.push((2, tr("偶数页", "Even Pages")));
                }
                if let Some(s) = ui_kit::dialog_segmented_pills(ui, Some(ui_st.hf_slot), &slots) {
                    ui_st.hf_slot = s;
                }
            }
        });
    });

    let slot = ui_st.hf_slot;
    let (raw_h_cur, raw_f_cur) = match slot {
        1 => (draft.first_header.clone(), draft.first_footer.clone()),
        2 => (draft.even_header.clone(), draft.even_footer.clone()),
        _ => (draft.header.clone(), draft.footer.clone()),
    };

    // 2. WPS 快捷预设下拉 + 仿真纸面实时效果预览
    let sim_start = draft.first_page_number.unwrap_or(1) as usize;
    let sim_page = if slot == 2 {
        sim_start.saturating_add(1)
    } else {
        sim_start
    };
    let sim_total = total_pages.max(1);
    let (hl, hc, hr) = header_parts_with_ctx(&raw_h_cur, sim_page, sim_total, Some(hctx));
    let (fl, fc, fr) = header_parts_with_ctx(&raw_f_cur, sim_page, sim_total, Some(hctx));

    let h_presets = header_presets(en);
    let f_presets = footer_presets(en);
    let h_preset_label = h_presets
        .iter()
        .find(|&&(_, val)| val == raw_h_cur)
        .map(|&(lbl, _)| lbl)
        .unwrap_or(tr("(自定义页眉)", "(Custom Header)"));
    let f_preset_label = f_presets
        .iter()
        .find(|&&(_, val)| val == raw_f_cur)
        .map(|&(lbl, _)| lbl)
        .unwrap_or(tr("(自定义页脚)", "(Custom Footer)"));

    let mut set_header_raw: Option<String> = None;
    let mut set_footer_raw: Option<String> = None;

    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, tr("快捷预设与实时预览", "Presets & Live Preview"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui_kit::compact_button(ui, tr("清空本页", "Clear")).clicked() {
                    set_header_raw = Some(String::new());
                    set_footer_raw = Some(String::new());
                }
                if ui_kit::compact_button(ui, tr("财务归档模板", "Archive Template")).clicked() {
                    set_header_raw = Some(
                        tr("&L&F&C&A&R制表日期：&D", "&L&F&C&A&RDate: &D").to_string(),
                    );
                    set_footer_raw = Some(
                        tr(
                            "&L内部资料&C第 &P 页，共 &N 页&R&D &T",
                            "&LInternal Use&CPage &P of &N&R&D &T",
                        )
                        .to_string(),
                    );
                }
            });
        });

        let combo_w = (ui.available_width() - 80.0).clamp(220.0, 460.0);
        egui::Grid::new("ps_hf_presets_grid")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(tr("页眉预设：", "Header:"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let _ = ui_kit::combo_box_custom(
                    ui,
                    ("ps_hdr_preset", slot),
                    h_preset_label,
                    combo_w,
                    |ui, close| {
                        for &(lbl, code) in h_presets {
                            if ui_kit::combo_option_row(
                                ui,
                                lbl,
                                raw_h_cur == code,
                                (combo_w - 12.0).max(160.0),
                            )
                            .clicked()
                            {
                                set_header_raw = Some(code.to_string());
                                *close = true;
                            }
                        }
                    },
                );
                ui.end_row();

                ui.label(
                    egui::RichText::new(tr("页脚预设：", "Footer:"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let _ = ui_kit::combo_box_custom(
                    ui,
                    ("ps_ftr_preset", slot),
                    f_preset_label,
                    combo_w,
                    |ui, close| {
                        for &(lbl, code) in f_presets {
                            if ui_kit::combo_option_row(
                                ui,
                                lbl,
                                raw_f_cur == code,
                                (combo_w - 12.0).max(160.0),
                            )
                            .clicked()
                            {
                                set_footer_raw = Some(code.to_string());
                                *close = true;
                            }
                        }
                    },
                );
                ui.end_row();
            });

        // 实时纸面页眉/页脚渲染预览条
        egui::Frame::NONE
            .fill(pal.grid_bg)
            .stroke(Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(5.0)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(if en {
                        format!("Rendered Preview (Page {sim_page} of {sim_total})")
                    } else {
                        format!("实时渲染效果（模拟第 {sim_page} 页 / 共 {sim_total} 页）")
                    })
                    .size(11.0)
                    .color(pal.text_muted),
                );
                paint_hf_preview_strip(ui, &hl, &hc, &hr, tr("（页眉为空）", "(Empty header)"), pal);
                ui.separator();
                paint_hf_preview_strip(ui, &fl, &fc, &fr, tr("（页脚为空）", "(Empty footer)"), pal);
            });
    });

    if let Some(new_h) = set_header_raw {
        let zones = split_hf_zones(&new_h);
        match slot {
            1 => {
                draft.first_header = new_h;
                ui_st.hf_first_header = zones;
            }
            2 => {
                draft.even_header = new_h;
                ui_st.hf_even_header = zones;
            }
            _ => {
                draft.header = new_h;
                ui_st.hf_header = zones;
            }
        }
    }
    if let Some(new_f) = set_footer_raw {
        let zones = split_hf_zones(&new_f);
        match slot {
            1 => {
                draft.first_footer = new_f;
                ui_st.hf_first_footer = zones;
            }
            2 => {
                draft.even_footer = new_f;
                ui_st.hf_even_footer = zones;
            }
            _ => {
                draft.footer = new_f;
                ui_st.hf_footer = zones;
            }
        }
    }

    // 3. 左 / 中 / 右三区可视化自定义编辑 + 动态字段一键插入
    let zone_names = [
        tr("页眉·左区", "Header Left"),
        tr("页眉·中区", "Header Center"),
        tr("页眉·右区", "Header Right"),
        tr("页脚·左区", "Footer Left"),
        tr("页脚·中区", "Footer Center"),
        tr("页脚·右区", "Footer Right"),
    ];
    let active_idx = usize::from(ui_st.hf_active_zone.min(5));
    let (hdr_zones, ftr_zones) = match slot {
        1 => (&mut ui_st.hf_first_header, &mut ui_st.hf_first_footer),
        2 => (&mut ui_st.hf_even_header, &mut ui_st.hf_even_footer),
        _ => (&mut ui_st.hf_header, &mut ui_st.hf_footer),
    };
    let mut hdr_edited = false;
    let mut ftr_edited = false;

    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
        ui.horizontal_wrapped(|ui| {
            ui_kit::dialog_section_title(
                ui,
                tr("自定义三区内容（左 / 中 / 右）", "Custom Left / Center / Right"),
            );
            ui.label(
                egui::RichText::new(if en {
                    format!("Target: {}", zone_names[active_idx])
                } else {
                    format!("插入目标：{}", zone_names[active_idx])
                })
                .size(11.0)
                .color(pal.accent),
            );
        });

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
            for (lbl, tok) in [
                (tr("页码 &P", "Page &P"), "&P"),
                (tr("总页数 &N", "Pages &N"), "&N"),
                (tr("日期 &D", "Date &D"), "&D"),
                (tr("时间 &T", "Time &T"), "&T"),
                (tr("文件名 &F", "File &F"), "&F"),
                (tr("工作表 &A", "Sheet &A"), "&A"),
                (tr("路径 &Z", "Path &Z"), "&Z"),
            ] {
                if ui_kit::dialog_chip(ui, false, lbl, false, 21.0, tok).clicked() {
                    if active_idx < 3 {
                        hdr_zones[active_idx].push_str(tok);
                        hdr_edited = true;
                    } else {
                        ftr_zones[active_idx - 3].push_str(tok);
                        ftr_edited = true;
                    }
                }
            }
        });

        let col_labels = [
            tr("左区", "Left"),
            tr("中区", "Center"),
            tr("右区", "Right"),
        ];
        ui.label(
            egui::RichText::new(tr("页眉", "Header"))
                .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL))
                .color(pal.text),
        );
        ui.columns(3, |cols| {
            for (i, title) in col_labels.iter().enumerate() {
                let is_active = ui_st.hf_active_zone == i as u8;
                cols[i].label(
                    egui::RichText::new(*title)
                        .size(11.0)
                        .color(if is_active { pal.accent } else { pal.text_weak }),
                );
                let resp = ui_kit::singleline_edit_with_id(
                    &mut cols[i],
                    egui::Id::new(("ps_hf_hdr_zone", slot, i)),
                    &mut hdr_zones[i],
                    |te| te.desired_width(f32::INFINITY).hint_text(*title),
                );
                if resp.gained_focus() || resp.has_focus() {
                    ui_st.hf_active_zone = i as u8;
                }
                if resp.changed() {
                    hdr_edited = true;
                }
            }
        });

        ui.label(
            egui::RichText::new(tr("页脚", "Footer"))
                .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL))
                .color(pal.text),
        );
        ui.columns(3, |cols| {
            for (i, title) in col_labels.iter().enumerate() {
                let zone_i = (3 + i) as u8;
                let is_active = ui_st.hf_active_zone == zone_i;
                cols[i].label(
                    egui::RichText::new(*title)
                        .size(11.0)
                        .color(if is_active { pal.accent } else { pal.text_weak }),
                );
                let resp = ui_kit::singleline_edit_with_id(
                    &mut cols[i],
                    egui::Id::new(("ps_hf_ftr_zone", slot, i)),
                    &mut ftr_zones[i],
                    |te| te.desired_width(f32::INFINITY).hint_text(*title),
                );
                if resp.gained_focus() || resp.has_focus() {
                    ui_st.hf_active_zone = zone_i;
                }
                if resp.changed() {
                    ftr_edited = true;
                }
            }
        });
    });

    if hdr_edited {
        let composed = compose_hf_zones(hdr_zones);
        match slot {
            1 => draft.first_header = composed,
            2 => draft.even_header = composed,
            _ => draft.header = composed,
        }
    }
    if ftr_edited {
        let composed = compose_hf_zones(ftr_zones);
        match slot {
            1 => draft.first_footer = composed,
            2 => draft.even_footer = composed,
            _ => draft.footer = composed,
        }
    }
}

fn paint_hf_preview_strip(
    ui: &mut egui::Ui,
    left: &str,
    center: &str,
    right: &str,
    empty_hint: &str,
    pal: theme::ThemePalette,
) {
    let row_w = ui.available_width();
    ui.allocate_ui(Vec2::new(row_w, 20.0), |ui| {
        if left.is_empty() && center.is_empty() && right.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new(empty_hint)
                        .size(11.0)
                        .color(pal.text_muted),
                );
            });
        } else {
            ui.columns(3, |c| {
                c[0].add(
                    egui::Label::new(egui::RichText::new(left).size(12.0).color(pal.text))
                        .truncate(),
                );
                c[1].vertical_centered(|u| {
                    u.add(
                        egui::Label::new(egui::RichText::new(center).size(12.0).color(pal.text))
                            .truncate(),
                    );
                });
                c[2].with_layout(egui::Layout::right_to_left(egui::Align::Center), |u| {
                    u.add(
                        egui::Label::new(egui::RichText::new(right).size(12.0).color(pal.text))
                            .truncate(),
                    );
                });
            });
        }
    });
}

// ============================================================================
// Tab 3: 工作表（WPS 可编辑打印区域/标题行/标题列 + 表格拾取 + N/Z 顺序图示 + 分页符管理）
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_sheet_tab(
    ui: &mut egui::Ui,
    sheet_name: &str,
    draft: &mut PageSetup,
    ui_st: &mut PageSetupUiState,
    sel: (u32, u32),
    sel_rect: (u32, u32, u32, u32),
    used_bounds: Option<(u32, u32, u32, u32)>,
    in_preview: bool,
    printers: &[String],
    printer: &mut String,
    copies: &mut u32,
    range: &mut u8,
    from: &mut u32,
    to: &mut u32,
    total_pages: u32,
    do_refresh_printers: &mut bool,
    start_pick: &mut Option<PageSetupPickTarget>,
    pal: theme::ThemePalette,
    en: bool,
) {
    let tr = crate::i18n::pick;

    // 1. 打印区域与打印标题（支持直接输入 + 一键首行/首列/选区/已用区 + 折起回表拾取）
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.0;
        ui_kit::dialog_section_title(ui, tr("打印区域与打印标题", "Print Area & Print Titles"));
        let input_w = if en { 170.0_f32 } else { 184.0_f32 };

        egui::Grid::new("ps_sheet_ranges_grid")
            .num_columns(3)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                // 打印区域
                ui.label(
                    egui::RichText::new(tr("打印区域：", "Print area:"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let pa_resp = ui_kit::singleline_edit_with_id(
                    ui,
                    egui::Id::new("ps_print_area_input"),
                    &mut ui_st.print_area_text,
                    |te| {
                        te.desired_width(input_w).hint_text(tr(
                            "留空=已用区域，如 A1:H45",
                            "Blank = used range, e.g. A1:H45",
                        ))
                    },
                );
                if draft.print_areas().len() > 1 {
                    pa_resp.clone().on_hover_text(tr(
                        "只显示首段。修改、拾取或清空将替换全部打印区域。",
                        "First area shown. Editing, picking or clearing replaces all print areas.",
                    ));
                }
                if pa_resp.changed() || ui_kit::text_edit_enter_submitted(ui, &pa_resp) {
                    match print_area_on_sheet(&ui_st.print_area_text, sheet_name, en) {
                        Ok(parsed) => {
                            // Merely confirming an imported primary rectangle may
                            // not erase the other areas the single box cannot show.
                            if pa_resp.changed() || draft.print_area != parsed {
                                draft.replace_print_area(parsed);
                            }
                            ui_st.print_area_err = None;
                        }
                        Err(msg) => ui_st.print_area_err = Some(msg),
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if ui_kit::compact_button(ui, tr("拾取", "Pick"))
                        .on_hover_text(tr(
                            "暂时收起弹窗，直接在工作表中拖选打印区域",
                            "Temporarily collapse and drag-select range on the sheet",
                        ))
                        .clicked()
                    {
                        *start_pick = Some(PageSetupPickTarget::PrintArea);
                    }
                    if ui_kit::compact_button(ui, tr("选区", "Sel")).clicked() {
                        draft.replace_print_area(Some(sel_rect));
                        ui_st.print_area_text = format_print_area(sel_rect);
                        ui_st.print_area_err = None;
                    }
                    ui.add_enabled_ui(used_bounds.is_some(), |ui| {
                        if ui_kit::compact_button(ui, tr("已用区", "Used")).clicked()
                            && let Some(ub) = used_bounds
                        {
                            draft.replace_print_area(Some(ub));
                            ui_st.print_area_text = format_print_area(ub);
                            ui_st.print_area_err = None;
                        }
                    });
                    ui.add_enabled_ui(
                        draft.print_area.is_some() || !ui_st.print_area_text.is_empty(),
                        |ui| {
                            if ui_kit::compact_button(ui, tr("清除", "Clear")).clicked() {
                                draft.replace_print_area(None);
                                ui_st.print_area_text.clear();
                                ui_st.print_area_err = None;
                            }
                        },
                    );
                });
                ui.end_row();

                // 顶端标题行
                ui.label(
                    egui::RichText::new(tr("顶端标题行：", "Repeat rows:"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let tr_resp = ui_kit::singleline_edit_with_id(
                    ui,
                    egui::Id::new("ps_title_rows_input"),
                    &mut ui_st.title_rows_text,
                    |te| {
                        te.desired_width(input_w)
                            .hint_text(tr("如 1:2 或 $1:$2", "e.g. 1:2 or $1:$2"))
                    },
                );
                if tr_resp.changed() || ui_kit::text_edit_enter_submitted(ui, &tr_resp) {
                    match parse_title_rows_input(&ui_st.title_rows_text, en) {
                        Ok(parsed) => {
                            draft.title_rows = parsed;
                            ui_st.title_rows_err = None;
                        }
                        Err(msg) => ui_st.title_rows_err = Some(msg),
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if ui_kit::compact_button(ui, tr("拾取", "Pick"))
                        .on_hover_text(tr(
                            "暂时收起弹窗，直接在工作表中拖选每页重复的顶端标题行",
                            "Temporarily collapse and pick repeat rows on the sheet",
                        ))
                        .clicked()
                    {
                        *start_pick = Some(PageSetupPickTarget::TitleRows);
                    }
                    if ui_kit::compact_button(ui, tr("首行", "Row 1"))
                        .on_hover_text(tr("每页重复第 1 行 ($1:$1)", "Repeat Row 1 ($1:$1)"))
                        .clicked()
                    {
                        draft.title_rows = Some((0, 0));
                        ui_st.title_rows_text = format_title_rows((0, 0));
                        ui_st.title_rows_err = None;
                    }
                    if ui_kit::compact_button(ui, tr("选区行", "Sel Rows")).clicked() {
                        draft.title_rows = Some((sel_rect.0, sel_rect.2));
                        ui_st.title_rows_text = format_title_rows((sel_rect.0, sel_rect.2));
                        ui_st.title_rows_err = None;
                    }
                    ui.add_enabled_ui(
                        draft.title_rows.is_some() || !ui_st.title_rows_text.is_empty(),
                        |ui| {
                            if ui_kit::compact_button(ui, tr("清除", "Clear")).clicked() {
                                draft.title_rows = None;
                                ui_st.title_rows_text.clear();
                                ui_st.title_rows_err = None;
                            }
                        },
                    );
                });
                ui.end_row();

                // 左侧标题列
                ui.label(
                    egui::RichText::new(tr("左侧标题列：", "Repeat cols:"))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
                let tc_resp = ui_kit::singleline_edit_with_id(
                    ui,
                    egui::Id::new("ps_title_cols_input"),
                    &mut ui_st.title_cols_text,
                    |te| {
                        te.desired_width(input_w)
                            .hint_text(tr("如 A:B 或 $A:$B", "e.g. A:B or $A:$B"))
                    },
                );
                if tc_resp.changed() || ui_kit::text_edit_enter_submitted(ui, &tc_resp) {
                    match parse_title_cols_input(&ui_st.title_cols_text, en) {
                        Ok(parsed) => {
                            draft.title_cols = parsed;
                            ui_st.title_cols_err = None;
                        }
                        Err(msg) => ui_st.title_cols_err = Some(msg),
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if ui_kit::compact_button(ui, tr("拾取", "Pick"))
                        .on_hover_text(tr(
                            "暂时收起弹窗，直接在工作表中拖选每页重复的左侧标题列",
                            "Temporarily collapse and pick repeat columns on the sheet",
                        ))
                        .clicked()
                    {
                        *start_pick = Some(PageSetupPickTarget::TitleCols);
                    }
                    if ui_kit::compact_button(ui, tr("首列", "Col A"))
                        .on_hover_text(tr("每页重复 A 列 ($A:$A)", "Repeat Column A ($A:$A)"))
                        .clicked()
                    {
                        draft.title_cols = Some((0, 0));
                        ui_st.title_cols_text = format_title_cols((0, 0));
                        ui_st.title_cols_err = None;
                    }
                    if ui_kit::compact_button(ui, tr("选区列", "Sel Cols")).clicked() {
                        draft.title_cols = Some((sel_rect.1, sel_rect.3));
                        ui_st.title_cols_text = format_title_cols((sel_rect.1, sel_rect.3));
                        ui_st.title_cols_err = None;
                    }
                    ui.add_enabled_ui(
                        draft.title_cols.is_some() || !ui_st.title_cols_text.is_empty(),
                        |ui| {
                            if ui_kit::compact_button(ui, tr("清除", "Clear")).clicked() {
                                draft.title_cols = None;
                                ui_st.title_cols_text.clear();
                                ui_st.title_cols_err = None;
                            }
                        },
                    );
                });
                ui.end_row();
            });

        for err in [
            ui_st.print_area_err.as_deref(),
            ui_st.title_rows_err.as_deref(),
            ui_st.title_cols_err.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            ui.label(egui::RichText::new(err).size(11.0).color(pal.err_fg));
        }
    });

    // 2. 打印选项（左）+ WPS 可视化打印顺序图示（右）
    let avail_w = ui.available_width();
    let left_w = (avail_w * 0.56).max(260.0);
    let right_w = (avail_w - left_w - 8.0).max(200.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.vertical(|ui| {
            ui.set_width(left_w);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(ui, tr("打印", "Print"));
                egui::Grid::new("ps_sheet_opts_grid")
                    .num_columns(2)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        ui.checkbox(&mut draft.gridlines, tr("网格线", "Gridlines"));
                        ui.checkbox(&mut draft.black_and_white, tr("单色打印", "Black and white"));
                        ui.end_row();
                        ui.checkbox(&mut draft.draft, tr("草稿质量", "Draft quality"));
                        ui.checkbox(&mut draft.headings, tr("行号列标", "Row & col headings"));
                        ui.end_row();
                    });
                ui.add_space(2.0);
                egui::Grid::new("ps_sheet_combos_grid")
                    .num_columns(2)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(tr("批注：", "Comments:"))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                        let _ = ui_kit::combo_box(
                            ui,
                            "ps_sheet_comments",
                            &mut draft.print_comments,
                            &[
                                (0u8, tr("（无）", "(None)")),
                                (1, tr("工作表末尾", "At end of sheet")),
                                (2, tr("如工作表所示", "As displayed on sheet")),
                            ],
                            172.0,
                        );
                        ui.end_row();

                        ui.label(
                            egui::RichText::new(tr("错误值打印为：", "Cell errors as:"))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                        let _ = ui_kit::combo_box(
                            ui,
                            "ps_sheet_errors",
                            &mut draft.print_errors,
                            &[
                                (0u8, tr("显示值", "Displayed")),
                                (1, tr("空白", "<blank>")),
                                (2, "--"),
                                (3, "#N/A"),
                            ],
                            172.0,
                        );
                        ui.end_row();
                    });
            });
        });

        ui.vertical(|ui| {
            ui.set_width(right_w);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(ui, tr("打印顺序", "Page Order"));
                let card_w = ui.available_width();
                if paint_page_order_card(
                    ui,
                    "ps_order_down_over",
                    card_w,
                    !draft.page_order_over_then_down,
                    false,
                    tr("先列后行", "Down, then over"),
                    pal,
                )
                .clicked()
                {
                    draft.page_order_over_then_down = false;
                }
                if paint_page_order_card(
                    ui,
                    "ps_order_over_down",
                    card_w,
                    draft.page_order_over_then_down,
                    true,
                    tr("先行后列", "Over, then down"),
                    pal,
                )
                .clicked()
                {
                    draft.page_order_over_then_down = true;
                }
            });
        });
    });

    // 3. 手动分页符管理（按指定行/列插入 + 逐个芯片删除 + 一键重置）
    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, tr("手动分页符", "Manual Page Breaks"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let any_brk = !draft.row_breaks.is_empty() || !draft.col_breaks.is_empty();
                ui.add_enabled_ui(any_brk, |ui| {
                    if ui_kit::compact_button(ui, tr("重置全部分页符", "Reset All Breaks"))
                        .clicked()
                    {
                        draft.row_breaks.clear();
                        draft.col_breaks.clear();
                    }
                });
            });
        });

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                egui::RichText::new(tr("行前分页：第", "Row break before:"))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            let mut r_val = ui_st.add_row_break.clamp(2, MAX_ROW_1BASED) as f64;
            if ui_kit::spin(ui, &mut r_val, 2.0, f64::from(MAX_ROW_1BASED), 1.0, 68.0) {
                ui_st.add_row_break = r_val.round().clamp(2.0, f64::from(MAX_ROW_1BASED)) as u32;
            }
            if !en {
                ui.label(
                    egui::RichText::new("行")
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
            }
            if ui_kit::compact_button(ui, tr("+ 行分页", "+ Row")).clicked() {
                let r0 = ui_st.add_row_break.saturating_sub(1);
                if r0 > 0 {
                    draft.row_breaks.push(r0);
                    draft.row_breaks.sort_unstable();
                    draft.row_breaks.dedup();
                }
            }
            ui.separator();
            ui.label(
                egui::RichText::new(tr("列前分页：第", "Col break before:"))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            let col_resp = ui_kit::singleline_edit_with_id(
                ui,
                egui::Id::new("ps_add_col_break_input"),
                &mut ui_st.add_col_break_text,
                |te| te.desired_width(48.0).hint_text("B"),
            );
            if !en {
                ui.label(
                    egui::RichText::new("列")
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                );
            }
            let parsed_col = parse_col_break_input(&ui_st.add_col_break_text).filter(|&c| c > 0);
            let add_col_hit = ui
                .add_enabled_ui(parsed_col.is_some(), |ui| {
                    ui_kit::compact_button(ui, tr("+ 列分页", "+ Col")).clicked()
                })
                .inner
                || (parsed_col.is_some() && ui_kit::text_edit_enter_submitted(ui, &col_resp));
            if add_col_hit && let Some(c0) = parsed_col {
                draft.col_breaks.push(c0);
                draft.col_breaks.sort_unstable();
                draft.col_breaks.dedup();
            }
        });

        // 已有分页符芯片清单（单击即可移除对应分页符）
        if draft.row_breaks.is_empty() && draft.col_breaks.is_empty() {
            ui.label(
                egui::RichText::new(if en {
                    format!(
                        "No manual breaks (active cell: Row {}, Col {})",
                        sel.0 + 1,
                        sheetcore::model::col_label(sel.1)
                    )
                } else {
                    format!(
                        "当前无手动分页符（活动格：第 {} 行、{} 列）",
                        sel.0 + 1,
                        sheetcore::model::col_label(sel.1)
                    )
                })
                .size(11.0)
                .color(pal.text_muted),
            );
        } else {
            let mut remove_row: Option<u32> = None;
            let mut remove_col: Option<u32> = None;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                for &r in &draft.row_breaks {
                    let lbl = if en {
                        format!("Row {} ×", r + 1)
                    } else {
                        format!("第 {} 行前 ×", r + 1)
                    };
                    if ui_kit::dialog_chip(ui, true, &lbl, false, 21.0, "").clicked() {
                        remove_row = Some(r);
                    }
                }
                for &c in &draft.col_breaks {
                    let lbl = if en {
                        format!("Col {} ×", sheetcore::model::col_label(c))
                    } else {
                        format!("第 {} 列前 ×", sheetcore::model::col_label(c))
                    };
                    if ui_kit::dialog_chip(ui, true, &lbl, false, 21.0, "").clicked() {
                        remove_col = Some(c);
                    }
                }
            });
            if let Some(r) = remove_row {
                draft.row_breaks.retain(|&x| x != r);
            }
            if let Some(c) = remove_col {
                draft.col_breaks.retain(|&x| x != c);
            }
        }
    });

    // 4. 从功能区打开（非打印预览）时提供可折叠「打印机与输出范围」，保持打印预览下页面零冗余
    if !in_preview {
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::disclosure_header(
                ui,
                &mut ui_st.output_expanded,
                tr("打印机、份数与页码范围", "Printer, Copies & Page Range"),
            );
            if ui_st.output_expanded {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(tr("打印机：", "Printer:"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    let sys_def = tr("系统默认", "System Default");
                    let text = if printer.is_empty() {
                        sys_def.to_string()
                    } else {
                        printer.clone()
                    };
                    let _ = ui_kit::combo_box_custom(
                        ui,
                        "page_printer",
                        &text,
                        310.0,
                        |ui, close| {
                            if ui_kit::combo_option_row(ui, sys_def, printer.is_empty(), 298.0)
                                .clicked()
                            {
                                printer.clear();
                                *close = true;
                            }
                            for p in printers {
                                if ui_kit::combo_option_row(ui, p, printer == p, 298.0).clicked() {
                                    *printer = p.clone();
                                    *close = true;
                                }
                            }
                        },
                    );
                    if ui_kit::compact_button(ui, tr("刷新", "Refresh")).clicked() {
                        *do_refresh_printers = true;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(tr("份数：", "Copies:"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    let mut cp = *copies as f64;
                    if ui_kit::spin(ui, &mut cp, 1.0, 99.0, 1.0, 64.0) {
                        *copies = cp.round().clamp(1.0, 99.0) as u32;
                    }
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(tr("页码：", "Pages:"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    if let Some(rg) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(*range),
                        &[
                            (0u8, tr("全部", "All")),
                            (1, tr("当前页", "Current")),
                            (2, tr("自定义", "Custom")),
                        ],
                    ) {
                        *range = rg;
                    }
                    if *range == 2 {
                        let mut f = *from as f64;
                        let max_p = total_pages.max(1) as f64;
                        ui.label(tr("从", "From"));
                        if ui_kit::spin(ui, &mut f, 1.0, max_p, 1.0, 56.0) {
                            *from = f.round().clamp(1.0, max_p) as u32;
                        }
                        let mut t = *to as f64;
                        ui.label(tr("到", "To"));
                        if ui_kit::spin(ui, &mut t, 1.0, max_p, 1.0, 56.0) {
                            *to = t.round().clamp(1.0, max_p) as u32;
                        }
                    }
                });
            }
        });
    }
}

// ============================================================================
// 视觉子组件（WPS 方向卡片 / N-Z 打印顺序卡片 / 比例页边距示意图 / 值胶囊）
// ============================================================================

fn page_setup_value_pill(ui: &mut egui::Ui, text: &str, pal: theme::ThemePalette, accent: bool) {
    egui::Frame::NONE
        .fill(if accent { pal.accent_tint } else { pal.card_bg })
        .stroke(Stroke::new(
            1.0_f32,
            if accent { pal.accent } else { pal.card_border },
        ))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(text)
                    .font(if accent {
                        FontId::monospace(12.0)
                    } else {
                        FontId::proportional(ui_kit::T_SMALL)
                    })
                    .color(if accent { pal.accent } else { pal.text }),
            );
        });
}

#[allow(clippy::too_many_arguments)]
fn paint_orientation_card(
    ui: &mut egui::Ui,
    id_salt: &str,
    width: f32,
    selected: bool,
    landscape: bool,
    title: &str,
    subtitle: &str,
    pal: theme::ThemePalette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 56.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = ui_kit::anim_hover(ui.ctx(), egui::Id::new(id_salt), !selected && resp.hovered());
    let fill = if selected {
        pal.accent_tint
    } else {
        ui_kit::lerp_color(pal.page_bg, pal.hover, hov_t)
    };
    let stroke = if selected {
        Stroke::new(1.5_f32, pal.accent)
    } else if resp.hovered() {
        Stroke::new(1.0_f32, pal.accent_border())
    } else {
        Stroke::new(1.0_f32, pal.card_border)
    };
    let p = ui.painter();
    p.rect(rect, 6.0, fill, stroke, egui::StrokeKind::Inside);

    // 迷你纸张矢量图标
    let icon_center = Pos2::new(rect.left() + 30.0, rect.center().y);
    let sheet_sz = if landscape {
        Vec2::new(30.0, 22.0)
    } else {
        Vec2::new(22.0, 30.0)
    };
    let sheet_r = Rect::from_center_size(icon_center, sheet_sz);
    let ink = if selected { pal.accent } else { pal.text_weak };
    p.rect(
        sheet_r,
        2.0,
        pal.card_bg,
        Stroke::new(1.2_f32, ink),
        egui::StrokeKind::Inside,
    );
    let line_col = if selected {
        pal.accent_border()
    } else {
        pal.card_border
    };
    let rows = if landscape { 3 } else { 4 };
    for r in 0..rows {
        let y = sheet_r.top() + 5.0 + r as f32 * ((sheet_r.height() - 10.0) / (rows - 1) as f32);
        p.line_segment(
            [Pos2::new(sheet_r.left() + 4.0, y), Pos2::new(sheet_r.right() - 4.0, y)],
            Stroke::new(1.0_f32, if r == 0 { ink } else { line_col }),
        );
    }

    let text_x = rect.left() + 56.0;
    p.text(
        Pos2::new(text_x, rect.center().y - 8.0),
        Align2::LEFT_CENTER,
        title,
        if selected {
            ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
        } else {
            FontId::proportional(ui_kit::T_BODY)
        },
        if selected { pal.accent } else { pal.text },
    );
    p.text(
        Pos2::new(text_x, rect.center().y + 9.0),
        Align2::LEFT_CENTER,
        subtitle,
        FontId::proportional(11.0),
        pal.text_weak,
    );

    ui_kit::focus_ring(ui, &resp, rect, 6.0);
    ui_kit::a11y_name(&resp, title, true, Some(selected));
    resp
}

#[allow(clippy::too_many_arguments)]
fn paint_page_order_card(
    ui: &mut egui::Ui,
    id_salt: &str,
    width: f32,
    selected: bool,
    over_then_down: bool,
    label: &str,
    pal: theme::ThemePalette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 54.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = ui_kit::anim_hover(ui.ctx(), egui::Id::new(id_salt), !selected && resp.hovered());
    let fill = if selected {
        pal.accent_tint
    } else {
        ui_kit::lerp_color(pal.page_bg, pal.hover, hov_t)
    };
    let stroke = if selected {
        Stroke::new(1.5_f32, pal.accent)
    } else if resp.hovered() {
        Stroke::new(1.0_f32, pal.accent_border())
    } else {
        Stroke::new(1.0_f32, pal.card_border)
    };
    let p = ui.painter();
    p.rect(rect, 6.0, fill, stroke, egui::StrokeKind::Inside);

    // 2×2 缩略页 + N/Z 型路径箭头（还原 WPS「打印顺序」经典图示）
    let origin = Pos2::new(rect.left() + 12.0, rect.center().y - 17.0);
    let cell_w = 18.0_f32;
    let cell_h = 15.0_f32;
    let gap_x = 6.0_f32;
    let gap_y = 4.0_f32;
    let ink = if selected { pal.accent } else { pal.text_weak };
    let nums = if over_then_down {
        ["1", "2", "3", "4"]
    } else {
        ["1", "3", "2", "4"]
    };
    let mut centers = [Pos2::ZERO; 4];
    for idx in 0..4usize {
        let r = idx / 2;
        let c = idx % 2;
        let cr = Rect::from_min_size(
            Pos2::new(
                origin.x + c as f32 * (cell_w + gap_x),
                origin.y + r as f32 * (cell_h + gap_y),
            ),
            Vec2::new(cell_w, cell_h),
        );
        centers[idx] = cr.center();
        p.rect(
            cr,
            1.5,
            pal.card_bg,
            Stroke::new(1.0_f32, if selected { pal.accent_border() } else { pal.card_border }),
            egui::StrokeKind::Inside,
        );
        p.text(
            cr.center(),
            Align2::CENTER_CENTER,
            nums[idx],
            FontId::proportional(10.0),
            if selected { pal.accent } else { pal.text_weak },
        );
    }
    let path = if over_then_down {
        // Z 型：1(0) -> 2(1) -> 3(2) -> 4(3)
        vec![centers[0], centers[1], centers[2], centers[3]]
    } else {
        // N 型：1(0) -> 2(2) -> 3(1) -> 4(3)
        vec![centers[0], centers[2], centers[1], centers[3]]
    };
    let path_col = Color32::from_rgba_unmultiplied(ink.r(), ink.g(), ink.b(), 150);
    p.add(egui::Shape::line(path, Stroke::new(1.2_f32, path_col)));

    p.text(
        Pos2::new(origin.x + cell_w * 2.0 + gap_x + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        if selected {
            ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
        } else {
            FontId::proportional(ui_kit::T_BODY)
        },
        if selected { pal.accent } else { pal.text },
    );

    ui_kit::focus_ring(ui, &resp, rect, 6.0);
    ui_kit::a11y_name(&resp, label, true, Some(selected));
    resp
}

fn paint_page_margin_preview(
    ui: &mut egui::Ui,
    draft: &PageSetup,
    avail_w: f32,
    avail_h: f32,
    pal: theme::ThemePalette,
) {
    let (box_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, avail_h), Sense::hover());
    ui.painter().rect(
        box_rect,
        6.0,
        pal.page_bg,
        Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );

    // 真实纸张纵横比
    let (mut pw_mm, mut ph_mm) = paper_mm(draft.paper);
    if draft.landscape {
        std::mem::swap(&mut pw_mm, &mut ph_mm);
    }
    let max_w = (avail_w - 28.0).max(64.0);
    let max_h = (avail_h - 18.0).max(64.0);
    let scale = (max_w / pw_mm).min(max_h / ph_mm);
    let pw = (pw_mm * scale).max(48.0);
    let ph = (ph_mm * scale).max(48.0);

    let sheet = Rect::from_center_size(box_rect.center(), Vec2::new(pw, ph));
    ui.painter().rect(
        sheet,
        2.0,
        pal.card_bg,
        Stroke::new(1.0_f32, pal.text_muted),
        egui::StrokeKind::Inside,
    );

    let px_per_in_x = pw / (pw_mm / 25.4).max(1.0);
    let px_per_in_y = ph / (ph_mm / 25.4).max(1.0);
    let ml = (draft.margins[0] * px_per_in_x).clamp(2.0, pw * 0.42);
    let mr = (draft.margins[1] * px_per_in_x).clamp(2.0, pw * 0.42);
    let mt = (draft.margins[2] * px_per_in_y).clamp(2.0, ph * 0.42);
    let mb = (draft.margins[3] * px_per_in_y).clamp(2.0, ph * 0.42);
    let mh = (draft.margins[4] * px_per_in_y).clamp(1.0, ph * 0.35);
    let mf = (draft.margins[5] * px_per_in_y).clamp(1.0, ph * 0.35);

    let inner = Rect::from_min_max(
        Pos2::new(
            (sheet.left() + ml).min(sheet.center().x - 6.0),
            (sheet.top() + mt).min(sheet.center().y - 6.0),
        ),
        Pos2::new(
            (sheet.right() - mr).max(sheet.center().x + 6.0),
            (sheet.bottom() - mb).max(sheet.center().y + 6.0),
        ),
    );

    // 页眉/页脚细虚线带
    let hf_stroke = Stroke::new(0.8_f32, pal.text_muted);
    let hy = (sheet.top() + mh).clamp(sheet.top() + 2.0, sheet.bottom() - 2.0);
    let fy = (sheet.bottom() - mf).clamp(sheet.top() + 2.0, sheet.bottom() - 2.0);
    ui.painter().add(egui::Shape::dashed_line(
        &[Pos2::new(sheet.left() + 2.0, hy), Pos2::new(sheet.right() - 2.0, hy)],
        hf_stroke,
        2.0,
        2.0,
    ));
    ui.painter().add(egui::Shape::dashed_line(
        &[Pos2::new(sheet.left() + 2.0, fy), Pos2::new(sheet.right() - 2.0, fy)],
        hf_stroke,
        2.0,
        2.0,
    ));

    // 主边距虚线
    let guide = Stroke::new(0.9_f32, pal.accent_border());
    for seg in [
        [Pos2::new(sheet.left(), inner.top()), Pos2::new(sheet.right(), inner.top())],
        [Pos2::new(sheet.left(), inner.bottom()), Pos2::new(sheet.right(), inner.bottom())],
        [Pos2::new(inner.left(), sheet.top()), Pos2::new(inner.left(), sheet.bottom())],
        [Pos2::new(inner.right(), sheet.top()), Pos2::new(inner.right(), sheet.bottom())],
    ] {
        ui.painter().add(egui::Shape::dashed_line(&seg, guide, 3.0, 2.0));
    }

    // 模拟表格块（随水平/垂直居中实时移动）
    let blk_w = (inner.width() * 0.64).max(14.0);
    let blk_h = (inner.height() * 0.56).max(14.0);
    let bx = if draft.center_h {
        inner.center().x - blk_w * 0.5
    } else {
        inner.left() + 2.0
    };
    let by = if draft.center_v {
        inner.center().y - blk_h * 0.5
    } else {
        inner.top() + 2.0
    };
    let blk = Rect::from_min_size(Pos2::new(bx, by), Vec2::new(blk_w, blk_h)).intersect(inner);
    ui.painter().rect(
        blk,
        1.5,
        pal.accent_tint,
        Stroke::new(1.0_f32, pal.accent),
        egui::StrokeKind::Inside,
    );
    for r in 1..4 {
        let y = blk.top() + blk.height() * (r as f32 / 4.0);
        ui.painter().line_segment(
            [Pos2::new(blk.left(), y), Pos2::new(blk.right(), y)],
            Stroke::new(0.7_f32, pal.accent_border()),
        );
    }
    for c in 1..3 {
        let x = blk.left() + blk.width() * (c as f32 / 3.0);
        ui.painter().line_segment(
            [Pos2::new(x, blk.top()), Pos2::new(x, blk.bottom())],
            Stroke::new(0.7_f32, pal.accent_border()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::model::{Cell, Value};

    #[test]
    fn page_setup_draft_merges_disjoint_margins_but_rejects_two_different_print_areas() {
        let _env = TestEnv::new("print-area-draft-owner");
        let mut base = PageSetup::default();
        base.print_area = Some((0, 0, 3, 1));
        let mut draft = base.clone();
        draft.margins[0] += 0.2;
        let mut live = base.clone();
        live.margins[1] += 0.3;
        live.print_area = Some((0, 0, 4, 1));
        let merged = merge_page_setup(&base, &draft, &live).unwrap();
        assert_eq!(merged.print_area, live.print_area);
        assert_eq!(merged.margins[0], draft.margins[0]);
        assert_eq!(merged.margins[1], live.margins[1]);
        draft.print_area = Some((0, 0, 5, 1));
        assert!(merge_page_setup(&base, &draft, &live).is_none());
        draft.print_area = live.print_area;
        assert_eq!(merge_page_setup(&base, &draft, &live), Some(merged));
    }

    #[test]
    fn page_setup_dialog_caches_pagination_across_redraws_and_invalidates_on_change() {
        let _env = TestEnv::new("page_setup_pagination_cache");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        for r in 0..120u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64 + 1.0),
                    formula: None,
                },
            );
        }

        app.open_page_setup();
        app.dialogs.page_setup.pagination_recompute_count = 0;

        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 760.0))),
            ..Default::default()
        };

        // 连续 5 帧重绘期间草稿与工作表均未变动：仅计算 1 次分页，后续帧全部命中缓存。
        for _ in 0..5 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 1,
            "page_setup_dialog must reuse cached pagination across unchanged redraws"
        );
        assert!(app.dialogs.page_setup.pagination_cache.is_some());

        // 修改页面方向草稿后失效并仅重算 1 次。
        app.dialogs.page_setup.page_setup_draft.landscape = true;
        for _ in 0..3 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 2,
            "changing page_setup_draft must invalidate pagination cache once"
        );

        // 工作表单元格变化后失效并仅重算 1 次。
        app.wb.sheets[0].set(
            260,
            0,
            Cell {
                value: Value::Text("Bottom".into()),
                formula: None,
            },
        );
        for _ in 0..3 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 3,
            "sheet cell change must invalidate page_setup pagination cache once"
        );

        // 工作表行高布局变化后失效并仅重算 1 次。
        app.wb.sheets[0].rows.set(0, 80.0);
        for _ in 0..2 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 4,
            "row height revision change must invalidate page_setup pagination cache once"
        );

        // 浮动对象（图表/图片）数量不变但锚点坐标变化时，即使未递增 doc_gen 也必须失效并重算。
        let mut ch = sheetcore::charts::Chart::default();
        ch.anchor = (0, 0, 10, 3);
        app.wb.sheets[0].charts.push(ch);
        let _ = ctx.run(input(), |c| {
            app.page_setup_dialog(c);
        });
        assert_eq!(app.dialogs.page_setup.pagination_recompute_count, 5);
        app.wb.sheets[0].charts[0].anchor = (0, 0, 10, 18);
        for _ in 0..2 {
            let _ = ctx.run(input(), |c| {
                app.page_setup_dialog(c);
            });
        }
        assert_eq!(
            app.dialogs.page_setup.pagination_recompute_count, 6,
            "moving chart anchor without changing count or doc_gen must invalidate pagination cache once"
        );

        // 取消对话框时清理分页缓存。
        app.cancel_page_setup();
        assert!(app.dialogs.page_setup.pagination_cache.is_none());
    }

    #[test]
    fn page_setup_wps_range_parsers_accept_excel_wps_notations_and_reject_invalid() {
        assert_eq!(print_area_on_sheet("", "利润表", false).unwrap(), None);
        assert_eq!(
            print_area_on_sheet("a1:h45", "利润表", false).unwrap(),
            Some((0, 0, 44, 7))
        );
        assert_eq!(
            print_area_on_sheet("'利润表'!$H$45：$A$1", "利润表", false).unwrap(),
            Some((0, 0, 44, 7))
        );
        assert_eq!(
            print_area_on_sheet("C5", "利润表", false).unwrap(),
            Some((4, 2, 4, 2))
        );
        assert!(print_area_on_sheet("A0:B2", "利润表", false).is_err());
        assert!(print_area_on_sheet("invalid", "利润表", false).is_err());
        assert_eq!(format_print_area((0, 0, 44, 7)), "$A$1:$H$45");

        assert_eq!(parse_title_rows_input("", false).unwrap(), None);
        assert_eq!(parse_title_rows_input("1:2", false).unwrap(), Some((0, 1)));
        assert_eq!(
            parse_title_rows_input("$3：$1", false).unwrap(),
            Some((0, 2))
        );
        assert_eq!(parse_title_rows_input("2", false).unwrap(), Some((1, 1)));
        assert_eq!(
            parse_title_rows_input("A1:G3", false).unwrap(),
            Some((0, 2))
        );
        assert!(parse_title_rows_input("0:2", false).is_err());
        assert!(parse_title_rows_input("A:B", false).is_err());
        assert_eq!(format_title_rows((0, 1)), "$1:$2");

        assert_eq!(parse_title_cols_input("", false).unwrap(), None);
        assert_eq!(parse_title_cols_input("A:B", false).unwrap(), Some((0, 1)));
        assert_eq!(
            parse_title_cols_input("$d：$b", false).unwrap(),
            Some((1, 3))
        );
        assert_eq!(parse_title_cols_input("C", false).unwrap(), Some((2, 2)));
        assert_eq!(
            parse_title_cols_input("B1:D20", false).unwrap(),
            Some((1, 3))
        );
        assert!(parse_title_cols_input("1:2", false).is_err());
        assert!(parse_title_cols_input("ZZZZ:A", false).is_err());
        assert_eq!(format_title_cols((0, 1)), "$A:$B");

        assert_eq!(parse_col_break_input("B"), Some(1));
        assert_eq!(parse_col_break_input(" $f "), Some(5));
        assert_eq!(parse_col_break_input("3"), Some(2));
        assert_eq!(parse_col_break_input("0"), None);
    }

    #[test]
    fn page_setup_stacked_over_print_preview_isolates_escape_and_keeps_child_modal_on_top() {
        let _env = TestEnv::new("page_setup_stacked_modal");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        for r in 0..80u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("行-{r}").into()),
                    formula: None,
                },
            );
        }
        app.dialogs.page_setup.print_preview = true;
        app.open_page_setup();

        let make_input = |t: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            time: Some(t),
            events,
            ..Default::default()
        };

        // 1) 首三帧稳定布局：按主循环顺序先绘打印预览，再绘页面设置。
        for k in 0..3 {
            let _ = ctx.run(make_input(k as f64 * 0.15, vec![]), |c| {
                ui_kit::reset_dialog_blocking(c);
                app.draw_print_studio(c);
                app.page_setup_dialog(c);
            });
        }
        assert!(app.dialogs.page_setup.print_preview);
        assert!(app.dialogs.page_setup.page_setup_open);

        // 2) 点击打印预览边缘（位于页面设置外侧）：子模态遮罩必须拦截点击，不得关闭页面设置或把打印预览抬升。
        let outer_click = Pos2::new(140.0, 140.0);
        let after_outer = click_at(&ctx, outer_click, 0.5, |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });
        assert!(app.dialogs.page_setup.page_setup_open);
        assert!(app.dialogs.page_setup.print_preview);

        // 3) 点完外缘后，直接点击堆叠在最顶层的「横向」卡片：必须正常命中并更新草稿（不得被遮罩吞掉）。
        let land_pos =
            find_label_center_in_shapes(&after_outer.shapes, "横向").expect("Landscape card");
        let _ = click_at(&ctx, land_pos, 0.8, |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });
        assert!(
            app.dialogs.page_setup.page_setup_draft.landscape,
            "clicking inside stacked Page Setup after clicking outer scrim must still work"
        );

        // 4) 按一次 Escape：只关闭页面设置，底层的打印预览必须保持打开！
        let _ = ctx.run(
            make_input(
                1.1,
                vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| {
                ui_kit::reset_dialog_blocking(c);
                app.draw_print_studio(c);
                app.page_setup_dialog(c);
            },
        );
        assert!(
            !app.dialogs.page_setup.page_setup_open,
            "first Escape must close child Page Setup dialog"
        );
        assert!(
            app.dialogs.page_setup.print_preview,
            "first Escape must NOT close parent Print Preview underneath"
        );

        // 5) 再按一次 Escape：此时无子弹窗，关闭打印预览。
        let _ = ctx.run(
            make_input(
                1.3,
                vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| {
                ui_kit::reset_dialog_blocking(c);
                app.draw_print_studio(c);
                app.page_setup_dialog(c);
            },
        );
        assert!(
            !app.dialogs.page_setup.print_preview,
            "second Escape must close Print Preview once child modal is gone"
        );
    }

    #[test]
    fn page_setup_standalone_then_stacked_over_print_preview_stays_clickable() {
        let _env = TestEnv::new("page_setup_standalone_then_stacked");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("测试".into()),
                formula: None,
            },
        );

        let make_input = |t: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            time: Some(t),
            events,
            ..Default::default()
        };

        // 1) Open Page Setup standalone first, then close it.
        app.open_page_setup();
        for k in 0..2 {
            let _ = ctx.run(make_input(k as f64 * 0.15, vec![]), |c| {
                ui_kit::reset_dialog_blocking(c);
                app.draw_print_studio(c);
                app.page_setup_dialog(c);
            });
        }
        app.dialogs.page_setup.page_setup_open = false;
        let _ = ctx.run(make_input(0.35, vec![]), |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });

        // 2) Now open Print Preview and stack Page Setup over it.
        app.dialogs.page_setup.print_preview = true;
        app.open_page_setup();
        let mut last_out = None;
        for k in 0..3 {
            last_out = Some(ctx.run(make_input(0.5 + k as f64 * 0.15, vec![]), |c| {
                ui_kit::reset_dialog_blocking(c);
                app.draw_print_studio(c);
                app.page_setup_dialog(c);
            }));
        }
        let land_pos = find_label_center_in_shapes(&last_out.unwrap().shapes, "横向")
            .expect("Landscape card");
        let _ = click_at(&ctx, land_pos, 1.0, |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });
        assert!(
            app.dialogs.page_setup.page_setup_draft.landscape,
            "Page Setup stacked over Print Preview after prior standalone open must stay clickable"
        );
    }

    #[test]
    fn page_setup_wps_tabs_preserve_untouched_draft_and_support_refedit_picking_and_protection() {
        let _env = TestEnv::new("page_setup_wps_contract");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "损益表".into();
        for r in 0..30u32 {
            for c in 0..6u32 {
                app.wb.sheets[0].set(
                    r,
                    c,
                    Cell {
                        value: Value::Number((r * 10 + c) as f64),
                        formula: None,
                    },
                );
            }
        }
        app.wb.sheets[0].page.header = "&L公司&C&A&R第 &P 页".into();
        app.wb.sheets[0].page.margins = [0.63, 0.57, 0.81, 0.77, 0.28, 0.29];
        let orig_page = app.wb.sheets[0].page.clone();

        // 1) 遍历全部 4 个页签并切换 mm/cm 单位：未手动改值时草稿必须与原配置完全一致（零漂移）。
        app.open_page_setup();
        let input = |t: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            time: Some(t),
            events,
            ..Default::default()
        };
        for tab in 0u8..4 {
            ctx.data_mut(|d| d.insert_temp(egui::Id::new(PAGE_SETUP_TAB_ID), tab));
            let _ = ctx.run(input(tab as f64 * 0.1, vec![]), |c| {
                app.page_setup_dialog(c);
            });
        }
        app.dialogs.page_setup.ui.margin_unit_cm = true;
        ctx.data_mut(|d| d.insert_temp(egui::Id::new(PAGE_SETUP_TAB_ID), 1u8));
        let _ = ctx.run(input(0.5, vec![]), |c| app.page_setup_dialog(c));
        assert_eq!(
            app.dialogs.page_setup.page_setup_draft, orig_page,
            "viewing all 4 WPS tabs and toggling mm/cm must not mutate draft"
        );

        // 2) 从打印预览中进入折起拾取模式：打印预览暂隐但 print_preview 保持 true，拖选松手自动回填并恢复预览与选区。
        app.dialogs.page_setup.print_preview = true;
        app.sel = (5, 2);
        app.sel_end = (5, 2);
        app.dialogs.page_setup.ui.picking = Some(PageSetupPickState {
            target: PageSetupPickTarget::TitleRows,
            original: crate::cell_edit::GridSelection::capture(&app),
            pick_time: 0.5,
            saw_grid_press: true,
            return_tab: 3,
        });
        // 模拟用户在工作表拖选了第 1~2 行并松开鼠标
        app.sel = (0, 0);
        app.sel_end = (1, 5);
        let _ = ctx.run(
            input(
                0.8,
                vec![egui::Event::PointerButton {
                    pos: Pos2::new(300.0, 420.0),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| {
                ui_kit::reset_dialog_blocking(c);
                app.draw_print_studio(c);
                app.page_setup_dialog(c);
            },
        );
        assert!(app.dialogs.page_setup.ui.picking.is_none());
        assert!(app.dialogs.page_setup.print_preview);
        assert_eq!(app.dialogs.page_setup.page_setup_draft.title_rows, Some((0, 1)));
        assert_eq!(app.dialogs.page_setup.ui.title_rows_text, "$1:$2");
        assert_eq!((app.sel, app.sel_end), ((5, 2), (5, 2)));

        // 3) 修改起始页码、打印区域、重复标题与分页符后提交，验证撤销/重做及保护拒写不误报成功。
        app.dialogs.page_setup.page_setup_draft.first_page_number = Some(5);
        app.dialogs.page_setup.page_setup_draft.print_area = Some((0, 0, 29, 5));
        app.dialogs.page_setup.page_setup_draft.title_cols = Some((0, 0));
        app.dialogs.page_setup.page_setup_draft.row_breaks = vec![15];
        app.dialogs.page_setup.page_setup_draft.col_breaks = vec![3];
        assert_eq!(app.apply_page_setup_draft(), Ok(true));
        let applied = app.wb.sheet(0).page.clone();
        assert_eq!(applied.first_page_number, Some(5));
        assert_eq!(applied.title_rows, Some((0, 1)));
        assert_eq!(applied.title_cols, Some((0, 0)));
        assert_eq!(applied.print_area, Some((0, 0, 29, 5)));
        assert_eq!(applied.row_breaks, vec![15]);
        assert_eq!(applied.col_breaks, vec![3]);

        // 撤销应恢复到 orig_page，重做应恢复到 applied。
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).page, orig_page);
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).page, applied);

        // 受保护工作表拒绝写入页面设置时，apply_page_setup_draft 必须返回 Err(()) 并保留拒绝提示。
        app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection::default());
        app.dialogs.page_setup.page_setup_open = false;
        app.open_page_setup();
        app.dialogs.page_setup.page_setup_draft.landscape = true;
        assert_eq!(app.apply_page_setup_draft(), Err(()));
        assert!(
            app.status.contains("受保护"),
            "protected sheet rejection must preserve reason in status, got: {}",
            app.status
        );
        assert_eq!(app.wb.sheet(0).page, applied);
    }

    fn find_label_center_in_shapes(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> Option<Pos2> {
        fn walk(shape: &egui::Shape, clip: Rect, needle: &str, exact: bool) -> Option<Pos2> {
            match shape {
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, clip, needle, exact)),
                egui::Shape::Text(t) => {
                    let txt = t.galley.text();
                    let matched = if exact {
                        txt == needle
                    } else {
                        txt.contains(needle)
                    };
                    if matched {
                        let r = t.galley.rect.translate(t.pos.to_vec2());
                        let c = r.center();
                        clip.contains(c).then_some(c)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        shapes
            .iter()
            .rev()
            .find_map(|cs| walk(&cs.shape, cs.clip_rect, needle, true))
            .or_else(|| {
                shapes
                    .iter()
                    .rev()
                    .find_map(|cs| walk(&cs.shape, cs.clip_rect, needle, false))
            })
    }

    fn click_at(
        ctx: &egui::Context,
        pos: Pos2,
        t: f64,
        mut draw: impl FnMut(&egui::Context),
    ) -> egui::FullOutput {
        let make = |time: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let _ = ctx.run(make(t, vec![egui::Event::PointerMoved(pos)]), |c| draw(c));
        let _ = ctx.run(
            make(
                t + 0.03,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| draw(c),
        );
        let _ = ctx.run(
            make(
                t + 0.06,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| draw(c),
        );
        ctx.run(make(t + 0.1, vec![]), |c| draw(c))
    }

    #[test]
    fn print_area_picker_ignores_scrollbar_drag_and_finishes_on_grid_release() {
        let _env = TestEnv::new("page-setup-scroll-pick");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(500, 0, Cell { value: Value::Number(42.0), formula: None });
        app.open_page_setup();
        app.dialogs.page_setup.ui.picking = Some(PageSetupPickState {
            target: PageSetupPickTarget::PrintArea,
            original: crate::cell_edit::GridSelection::capture(&app),
            pick_time: 0.0,
            saw_grid_press: false,
            return_tab: 3,
        });
        let mut time = 0.0;
        let mut draw = |app: &mut SheetApp, events| {
            time += 0.1;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(910.0, 512.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                ui_kit::reset_dialog_blocking(ctx);
                egui::CentralPanel::default().show(ctx, |ui| app.draw_grid(ui, ctx));
                app.page_setup_dialog(ctx);
            });
        };
        for _ in 0..3 {
            draw(&mut app, vec![]);
        }
        let grid = app.interaction.last_grid_hit.as_ref().unwrap().rect;
        let start = egui::pos2(grid.right() + 8.0, 36.0);
        let end = egui::pos2(grid.right() - 4.0, 380.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
        };
        draw(&mut app, vec![egui::Event::PointerMoved(start), button(start, true)]);
        draw(&mut app, vec![egui::Event::PointerMoved(end)]);
        draw(&mut app, vec![button(end, false)]);
        assert!(app.dialogs.page_setup.ui.picking.is_some());
        assert_eq!(app.dialogs.page_setup.page_setup_draft.print_area, None);

        let p = egui::pos2(350.0, 380.0);
        draw(&mut app, vec![egui::Event::PointerMoved(p)]);
        let cell = app.grid_cell_at_pos(p).unwrap();
        draw(&mut app, vec![button(p, true)]);
        draw(&mut app, vec![button(p, false)]);
        assert!(app.dialogs.page_setup.ui.picking.is_none());
        assert_eq!(app.dialogs.page_setup.page_setup_draft.print_area,
            Some((cell.0, cell.1, cell.0, cell.1)));
        assert_eq!(app.sel, (0, 0));
        assert_eq!(app.wb.sheet(0).page.print_area, None);
    }

    #[test]
    fn compact_print_dialogs_keep_footer_buttons_in_view() {
        let _env = TestEnv::new("compact-print-dialogs");
        for (width, height, preview) in [(1280.0, 800.0, true), (910.0, 512.0, true), (910.0, 512.0, false), (506.0, 280.0, false)] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
            let label = if preview {
                app.dialogs.page_setup.print_preview = true;
                crate::i18n::pick("关闭", "Close")
            } else {
                app.open_page_setup();
                crate::i18n::pick("确定", "OK")
            };
            let mut frame = 0;
            for tab in 0..if preview { 1u8 } else { 4u8 } {
                ctx.data_mut(|d| d.insert_temp(egui::Id::new(PAGE_SETUP_TAB_ID), tab));
                let mut button = None;
                for _ in 0..4 {
                    frame += 1;
                    let out = ctx.run(egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height))),
                        time: Some(frame as f64 * 0.2),
                        ..Default::default()
                    }, |ctx| {
                        ui_kit::reset_dialog_blocking(ctx);
                        app.draw_print_studio(ctx);
                        app.page_setup_dialog(ctx);
                    });
                    button = find_label_center_in_shapes(&out.shapes, label);
                    if !preview && width < 600.0 && let Some(ok) = button {
                        let reset = find_label_center_in_shapes(&out.shapes, crate::i18n::pick("恢复默认", "Reset")).unwrap();
                        let cancel = find_label_center_in_shapes(&out.shapes, crate::i18n::pick("取消", "Cancel")).unwrap();
                        assert!(reset.x + 84.0 <= ok.x && ok.x + 84.0 <= cancel.x);
                        if let Some(pdf) = find_label_center_in_shapes(&out.shapes, crate::i18n::pick("导出 PDF…", "Export PDF…")) {
                            assert!(pdf.y + 32.0 <= ok.y, "PDF {pdf:?} / OK {ok:?}");
                        }
                    }
                }
                let p = button.unwrap_or_else(|| panic!("{label} at {width}x{height}, tab {tab}"));
                assert!(p.y + 16.0 <= height, "{label} at {p:?} in {width}x{height}");
            }
        }
    }

    #[test]
    fn page_setup_wps_interactive_clicks_cover_fit_default_hf_presets_breaks_and_xlsx_roundtrip() {
        let env = TestEnv::new("page_setup_wps_interactive");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "月度财报".into();
        for r in 0..30u32 {
            for c in 0..6u32 {
                app.wb.sheets[0].set(
                    r,
                    c,
                    Cell {
                        value: Value::Number((r * 10 + c) as f64),
                        formula: None,
                    },
                );
            }
        }
        app.open_page_setup();

        let idle = |t: f64| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            time: Some(t),
            ..Default::default()
        };
        let mut t = 0.0_f64;
        let _ = ctx.run(idle(t), |c| app.page_setup_dialog(c));
        t += 0.2;
        let _ = ctx.run(idle(t), |c| app.page_setup_dialog(c));
        t += 0.2;
        let mut out = ctx.run(idle(t), |c| app.page_setup_dialog(c));

        // Tab 0: 点击「横向」卡片、点击「调整为」自动置为 1×1、点击「自定义」起始页码
        let land_pos = find_label_center_in_shapes(&out.shapes, "横向").expect("Landscape card");
        t += 0.2;
        out = click_at(&ctx, land_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.page_setup_draft.landscape);

        assert_eq!(
            (
                app.dialogs.page_setup.page_setup_draft.fit_width,
                app.dialogs.page_setup.page_setup_draft.fit_height
            ),
            (0, 0)
        );
        let fit_pos = find_label_center_in_shapes(&out.shapes, "调整为").expect("Fit radio");
        t += 0.2;
        out = click_at(&ctx, fit_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.page_setup_draft.fit_to_page);
        assert_eq!(
            (
                app.dialogs.page_setup.page_setup_draft.fit_width,
                app.dialogs.page_setup.page_setup_draft.fit_height
            ),
            (1, 1),
            "switching to Fit to from 0x0 must default to 1x1 like WPS/Excel"
        );

        let fpn_pos = find_label_center_in_shapes(&out.shapes, "自定义").expect("Custom first page");
        t += 0.2;
        out = click_at(&ctx, fpn_pos, t, |c| app.page_setup_dialog(c));
        assert_eq!(app.dialogs.page_setup.page_setup_draft.first_page_number, Some(1));
        app.dialogs.page_setup.page_setup_draft.first_page_number = Some(3);

        // Tab 1: 切至「页边距」，点击「窄」预设 + 切换「厘米 cm」+ 勾选「水平居中」
        let tab1_pos = find_label_center_in_shapes(&out.shapes, "页边距").expect("Margins tab");
        t += 0.2;
        out = click_at(&ctx, tab1_pos, t, |c| app.page_setup_dialog(c));
        let narrow_pos = find_label_center_in_shapes(&out.shapes, "窄").expect("Narrow preset");
        t += 0.2;
        out = click_at(&ctx, narrow_pos, t, |c| app.page_setup_dialog(c));
        assert!((app.dialogs.page_setup.page_setup_draft.margins[0] - 0.25).abs() < 1e-4);
        let cm_pos = find_label_center_in_shapes(&out.shapes, "厘米 cm").expect("cm unit pill");
        t += 0.2;
        out = click_at(&ctx, cm_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.ui.margin_unit_cm);
        assert!((app.dialogs.page_setup.page_setup_draft.margins[0] - 0.25).abs() < 1e-4);
        let ch_pos = find_label_center_in_shapes(&out.shapes, "水平居中").expect("Center H");
        t += 0.2;
        out = click_at(&ctx, ch_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.page_setup_draft.center_h);

        // Tab 2: 切至「页眉/页脚」，点击「财务归档模板」与「首页不同」
        let tab2_pos = find_label_center_in_shapes(&out.shapes, "页眉/页脚").expect("HF tab");
        t += 0.2;
        out = click_at(&ctx, tab2_pos, t, |c| app.page_setup_dialog(c));
        let tpl_pos =
            find_label_center_in_shapes(&out.shapes, "财务归档模板").expect("Archive template");
        t += 0.2;
        out = click_at(&ctx, tpl_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.page_setup_draft.header.contains("&A"));
        assert!(app.dialogs.page_setup.page_setup_draft.footer.contains("&P"));
        assert_eq!(app.dialogs.page_setup.ui.hf_header[1], "&A");
        let df_pos = find_label_center_in_shapes(&out.shapes, "首页不同").expect("Different first");
        t += 0.2;
        out = click_at(&ctx, df_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.page_setup_draft.different_first_page);

        // Tab 3: 切至「工作表」，点击「首行」「首列」「已用区」「先行后列」及手动行分页芯片增删
        let tab3_pos = find_label_center_in_shapes(&out.shapes, "工作表").expect("Sheet tab");
        t += 0.2;
        out = click_at(&ctx, tab3_pos, t, |c| app.page_setup_dialog(c));
        let row1_pos = find_label_center_in_shapes(&out.shapes, "首行").expect("Row 1 button");
        t += 0.2;
        out = click_at(&ctx, row1_pos, t, |c| app.page_setup_dialog(c));
        assert_eq!(app.dialogs.page_setup.page_setup_draft.title_rows, Some((0, 0)));
        assert_eq!(app.dialogs.page_setup.ui.title_rows_text, "$1:$1");

        let col1_pos = find_label_center_in_shapes(&out.shapes, "首列").expect("Col A button");
        t += 0.2;
        out = click_at(&ctx, col1_pos, t, |c| app.page_setup_dialog(c));
        assert_eq!(app.dialogs.page_setup.page_setup_draft.title_cols, Some((0, 0)));
        assert_eq!(app.dialogs.page_setup.ui.title_cols_text, "$A:$A");

        let used_pos = find_label_center_in_shapes(&out.shapes, "已用区").expect("Used range button");
        t += 0.2;
        out = click_at(&ctx, used_pos, t, |c| app.page_setup_dialog(c));
        assert_eq!(
            app.dialogs.page_setup.page_setup_draft.print_area,
            Some((0, 0, 29, 5))
        );

        let z_pos = find_label_center_in_shapes(&out.shapes, "先行后列").expect("Over then down");
        t += 0.2;
        out = click_at(&ctx, z_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.page_setup_draft.page_order_over_then_down);

        app.dialogs.page_setup.ui.add_row_break = 12;
        app.dialogs.page_setup.ui.add_col_break_text = "D".into();
        let add_row_pos =
            find_label_center_in_shapes(&out.shapes, "+ 行分页").expect("Add row break");
        t += 0.2;
        out = click_at(&ctx, add_row_pos, t, |c| app.page_setup_dialog(c));
        assert_eq!(app.dialogs.page_setup.page_setup_draft.row_breaks, vec![11]);
        let add_col_pos =
            find_label_center_in_shapes(&out.shapes, "+ 列分页").expect("Add col break");
        t += 0.2;
        out = click_at(&ctx, add_col_pos, t, |c| app.page_setup_dialog(c));
        assert_eq!(app.dialogs.page_setup.page_setup_draft.col_breaks, vec![3]);
        let chip_pos =
            find_label_center_in_shapes(&out.shapes, "第 12 行前 ×").expect("Row break chip");
        t += 0.2;
        out = click_at(&ctx, chip_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.page_setup_draft.row_breaks.is_empty());
        let col_chip_pos =
            find_label_center_in_shapes(&out.shapes, "第 D 列前 ×").expect("Col break chip");
        t += 0.2;
        out = click_at(&ctx, col_chip_pos, t, |c| app.page_setup_dialog(c));
        assert!(app.dialogs.page_setup.page_setup_draft.col_breaks.is_empty());

        // 重新添加一条分页符后点「确定」，并验证 XLSX 保存重开完全往返一致。
        app.dialogs.page_setup.page_setup_draft.row_breaks = vec![14];
        let ok_pos = find_label_center_in_shapes(&out.shapes, "确定").expect("OK button");
        t += 0.2;
        let _ = click_at(&ctx, ok_pos, t, |c| app.page_setup_dialog(c));
        assert!(!app.dialogs.page_setup.page_setup_open);

        let out_xlsx = env.path("wps_page_setup_roundtrip.xlsx");
        sheetcore::xlsx::save(&out_xlsx, &app.wb).expect("save xlsx");
        let reloaded = sheetcore::xlsx::load(&out_xlsx).expect("reload xlsx");
        let ps = &reloaded.sheet(0).page;
        assert!(ps.landscape);
        assert!(ps.fit_to_page);
        assert_eq!((ps.fit_width, ps.fit_height), (1, 1));
        assert_eq!(ps.first_page_number, Some(3));
        assert!((ps.margins[0] - 0.25).abs() < 1e-4);
        assert!(ps.center_h);
        assert!(ps.different_first_page);
        assert!(ps.header.contains("&A"));
        assert!(ps.footer.contains("&P"));
        assert_eq!(ps.print_area, Some((0, 0, 29, 5)));
        assert_eq!(ps.title_rows, Some((0, 0)));
        assert_eq!(ps.title_cols, Some((0, 0)));
        assert!(ps.page_order_over_then_down);
        assert_eq!(ps.row_breaks, vec![14]);
    }

    #[test]
    fn print_studio_quick_links_open_matching_page_setup_tabs_and_keyboard_flips_pages() {
        let _env = TestEnv::new("print_studio_wps_quick_links");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        for r in 0..140u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Text(format!("科目-{r}").into()),
                    formula: None,
                },
            );
        }
        app.dialogs.page_setup.print_preview = true;

        let make = |t: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
            time: Some(t),
            events,
            ..Default::default()
        };
        let mut t = 0.0_f64;
        let _ = ctx.run(make(t, vec![]), |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });
        t += 0.2;
        let _ = ctx.run(make(t, vec![]), |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });
        t += 0.2;
        let out = ctx.run(make(t, vec![]), |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });

        // 1) 键盘 PageDown / PageUp 翻页
        assert_eq!(app.dialogs.page_setup.preview_page, 0);
        t += 0.1;
        let _ = ctx.run(
            make(
                t,
                vec![egui::Event::Key {
                    key: egui::Key::PageDown,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| {
                ui_kit::reset_dialog_blocking(c);
                app.draw_print_studio(c);
                app.page_setup_dialog(c);
            },
        );
        assert_eq!(app.dialogs.page_setup.preview_page, 1);

        // 2) 常驻顶栏「页眉/页脚…」直达页签 2，且 Esc 仅关闭页面设置不关闭打印预览
        let hf_pos = find_label_center_in_shapes(&out.shapes, "页眉/页脚…").expect("HF quick btn");
        t += 0.2;
        let _ = click_at(&ctx, hf_pos, t, |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });
        assert!(app.dialogs.page_setup.page_setup_open);
        assert_eq!(
            ctx.data(|d| d.get_temp::<u8>(egui::Id::new(PAGE_SETUP_TAB_ID))),
            Some(2)
        );
        t += 0.2;
        let _ = ctx.run(
            make(
                t,
                vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |c| {
                ui_kit::reset_dialog_blocking(c);
                app.draw_print_studio(c);
                app.page_setup_dialog(c);
            },
        );
        assert!(!app.dialogs.page_setup.page_setup_open);
        assert!(app.dialogs.page_setup.print_preview);

        // 3) 常驻顶栏「打印标题…」直达页签 3
        let titles_pos =
            find_label_center_in_shapes(&out.shapes, "打印标题…").expect("Titles quick btn");
        t += 0.2;
        let _ = click_at(&ctx, titles_pos, t, |c| {
            ui_kit::reset_dialog_blocking(c);
            app.draw_print_studio(c);
            app.page_setup_dialog(c);
        });
        assert!(app.dialogs.page_setup.page_setup_open);
        assert_eq!(
            ctx.data(|d| d.get_temp::<u8>(egui::Id::new(PAGE_SETUP_TAB_ID))),
            Some(3)
        );
    }
}

#[cfg(test)]
#[test]
fn print_area_dialog_accepts_one_local_rectangle_and_preserves_prior_area_on_error() {
    use crate::i18n;
    let env = crate::test_env::TestEnv::new("print-area-qualifiers");
    env.sc("SC_AUTO_SHARE", "0");
    struct Restore(i18n::AppLang);
    impl Drop for Restore {
        fn drop(&mut self) {
            i18n::set_current_lang(self.0);
        }
    }
    let _restore = Restore(i18n::current_lang());
    let old = Some((0, 0, 3, 2));
    for (i, (raw, valid, expected)) in [
        ("'Sales'!$A$1:$B$8", true, Some((0, 0, 7, 1))),
        ("B8：A1", true, Some((0, 0, 7, 1))),
        ("", true, None),
        ("'Sales'!$A$1:$B$8,'Sales'!$D$9:$E$10", false, old),
        ("'Other'!$B$2:$C$4", false, old),
        ("'Sales'!", false, old),
        ("$A$1:$B$4,$D$9:$E$10", false, old),
    ]
    .into_iter()
    .enumerate()
    {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.print_studio.printers_requested = true;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        i18n::set_current_lang(i18n::AppLang::ZhCn);
        a.wb.sheet_mut(0).name = "Sales".into();
        a.wb.sheets.push(sheetcore::Sheet::new("Other"));
        a.wb.sheet_mut(0).page.print_area = old;
        a.wb.sheet_mut(0).page_dirty = true;
        for r in 0..12 {
            a.wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(100. + r as f64),
                    formula: None,
                },
            );
        }
        let mut t = 0.;
        let mut frame = |a: &mut SheetApp, events: Vec<egui::Event>, modifiers: egui::Modifiers| {
            t += 0.07;
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1380., 945.),
                    )),
                    events,
                    time: Some(t),
                    modifiers,
                    ..Default::default()
                },
                |c| {
                    ui_kit::reset_dialog_blocking(c);
                    egui::CentralPanel::default().show(c, |ui| a.draw_grid(ui, c));
                    a.page_setup_dialog(c);
                },
            )
        };
        let none = egui::Modifiers::NONE;
        let ctl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        for _ in 0..5 {
            let _ = frame(&mut a, vec![], none);
        }
        a.open_page_setup();
        ctx.data_mut(|d| d.insert_temp(egui::Id::new(PAGE_SETUP_TAB_ID), 3u8));
        for _ in 0..4 {
            let _ = frame(&mut a, vec![], none);
        }
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("ps_print_area_input")));
        let _ = frame(&mut a, vec![], none);
        let key = |key, pressed, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        let _ = frame(&mut a, vec![key(egui::Key::A, true, ctl)], ctl);
        let paste = if raw.is_empty() {
            key(egui::Key::Backspace, true, none)
        } else {
            egui::Event::Paste(raw.to_string())
        };
        let _ = frame(&mut a, vec![key(egui::Key::A, false, none), paste], none);
        let _ = frame(&mut a, vec![], none);
        let d = &a.dialogs.page_setup;
        assert_eq!(d.ui.print_area_text, raw);
        assert_eq!(d.ui.print_area_err.is_none(), valid, "{raw}");
        assert_eq!(d.page_setup_draft.print_area, expected, "{raw}");
        let out = frame(&mut a, vec![], none);
        let pos = out
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == "确定" => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("dialog confirmation");
        let _ = frame(&mut a, vec![egui::Event::PointerMoved(pos)], none);
        for pressed in [true, false] {
            let _ = frame(
                &mut a,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: none,
                }],
                none,
            );
        }
        let _ = frame(&mut a, vec![], none);
        assert_eq!(a.dialogs.page_setup.page_setup_open, !valid);
        if !valid {
            a.cancel_page_setup();
        }
        assert_eq!(a.wb.sheet(0).page.print_area, expected);
        let p = env.path(&format!("p-{i}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        let read = sheetcore::xlsx::load(&p).unwrap();
        assert_eq!(read.sheet(0).page.print_area, expected);
        assert_eq!(read.sheet(1).page.print_area, None);
    }
}

#[cfg(test)]
#[test]
fn picking_print_area_returns_the_complete_original_multiselection() {
    use crate::i18n::{self, AppLang};
    use egui::{Event, Modifiers, PointerButton};
    use sheetcore::{Cell, Sheet, Value, xlsx};

    struct Lang(AppLang);
    impl Drop for Lang {
        fn drop(&mut self) { i18n::set_current_lang(self.0); }
    }

    let env = crate::test_env::TestEnv::new("print-pick-multiselect");
    let _lang = Lang(i18n::current_lang());
    env.sc("SC_AUTO_SHARE", "0");
    for ctrl in [false, true] {
        for apply in [false, true] {
            let ctx = egui::Context::default();
            let mut a = SheetApp::new_with_context(&ctx, None);
            i18n::set_current_lang(AppLang::ZhCn);
            a.print_studio.printers_requested = true;
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            a.wb.sheet_mut(0).name = "Sales".into();
            a.wb.sheets.push(Sheet::new("Other"));
            for r in [0, 20, 22, 31, 139] {
                a.wb.sheet_mut(0).set(r, 0, Cell { value: Value::Number(100. + r as f64), formula: None });
            }
            let mut time = 0.;
            let mut frame = |a: &mut SheetApp, events, modifiers| {
                time += 0.07;
                ctx.run(egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1380., 945.))),
                    events, time: Some(time), modifiers, ..Default::default()
                }, |c| {
                    ui_kit::reset_dialog_blocking(c);
                    egui::CentralPanel::default().show(c, |ui| a.draw_grid(ui, c));
                    a.page_setup_dialog(c);
                })
            };
            let none = Modifiers::NONE;
            let ctl = Modifiers { ctrl: true, command: true, ..Default::default() };
            macro_rules! click {
                ($p:expr, $mods:expr) => {{
                    let pos = $p;
                    let modifiers = $mods;
                    let _ = frame(&mut a, vec![Event::PointerMoved(pos)], modifiers);
                    for pressed in [true, false] {
                        let _ = frame(&mut a, vec![Event::PointerMoved(pos), Event::PointerButton {
                            pos, button: PointerButton::Primary, pressed, modifiers,
                        }], modifiers);
                    }
                    let _ = frame(&mut a, vec![], none);
                }};
            }
            macro_rules! button {
                ($s:expr) => {{
                    for _ in 0..4 {
                        let _ = frame(&mut a, vec![], none);
                    }
                    let out = frame(&mut a, vec![], none);
                    let pos = out.shapes.iter().find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == $s
                            && s.clip_rect.intersects(t.visual_bounding_rect()) =>
                            Some(t.pos + t.galley.size() * 0.5),
                        _ => None,
                    }).unwrap_or_else(|| panic!("missing {}", $s));
                    click!(pos, none);
                }};
            }
            let cell = |a: &SheetApp, row, col| {
                let hit = a.interaction.last_grid_hit.as_ref().unwrap();
                let sh = a.wb.sheet(0);
                let pos = hit.rect.min + hit.header + Vec2::new(
                    sh.cols.pos(col) + sh.cols.size(col) * 0.5,
                    sh.rows.pos(row) + sh.rows.size(row) * 0.5,
                );
                assert_eq!(a.grid_cell_at_pos(pos), Some((row, col)));
                pos
            };
            for _ in 0..5 {
                let _ = frame(&mut a, vec![], none);
            }
            click!(cell(&a, 20, 1), none);
            click!(cell(&a, 22, 3), ctl);
            let before = (a.sel, a.sel_end, a.doc.view.extra_sel.clone(), a.sel_rects());
            assert_eq!(before.3, vec![(20, 1, 20, 1), (22, 3, 22, 3)]);
            let preserved = |a: &SheetApp| {
                assert_eq!((a.sel, a.sel_end, a.doc.view.extra_sel.clone(), a.sel_rects()),
                    before, "Ctrl={ctrl} apply={apply}");
            };
            a.open_page_setup();
            ctx.data_mut(|d| d.insert_temp(egui::Id::new(PAGE_SETUP_TAB_ID), 3u8));
            button!("拾取");
            assert!(a.dialogs.page_setup.ui.picking.is_some());
            click!(cell(&a, 31, 4), if ctrl { ctl } else { none });
            let area = Some((31, 4, 31, 4));
            assert!(a.dialogs.page_setup.ui.picking.is_none());
            assert_eq!(a.dialogs.page_setup.page_setup_draft.print_area, area);
            assert_eq!(a.wb.sheet(0).page.print_area, None);
            assert_eq!(a.undo.depth(), (0, 0));
            preserved(&a);
            button!(if apply { "确定" } else { "取消" });
            assert!(!a.dialogs.page_setup.page_setup_open);
            preserved(&a);
            let expected = if apply { area } else { None };
            assert_eq!(a.wb.sheet(0).page.print_area, expected);
            assert_eq!(a.undo.depth(), (if apply { 1 } else { 0 }, 0));
            let path = env.path(&format!("pick-{ctrl}-{apply}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            let disk = xlsx::load(&path).unwrap();
            assert_eq!(disk.sheet(0).page.print_area, expected);
            assert_eq!(disk.sheet(1).page.print_area, None);
        }
    }
}
