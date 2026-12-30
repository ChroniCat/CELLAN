//! 页面设置与打印模型（ISO/IEC 29500 完整口径 + 财务出版级扩展）：
//! 纸张、方向、边距、缩放、适应页数、打印区域、重复标题行/列、
//! 手动分页符、页面顺序、黑白/草稿打印、批注/错误值打印策略、
//! 首页/奇偶页不同页眉页脚，以及原生矢量水印。

use crate::model::Sheet;

#[inline]
fn f32_eq(a: f32, b: f32) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

/// 矢量水印配置（超越 Excel：原生支持斜角居中或满页平铺半透明水印）
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WatermarkConfig {
    pub text: String,
    pub font_size: f32,
    pub angle_deg: f32,
    pub color: [u8; 3],
    pub opacity: f32,
    pub tiled: bool,
}

impl PartialEq for WatermarkConfig {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            text,
            font_size,
            angle_deg,
            color,
            opacity,
            tiled,
        } = self;
        *text == other.text
            && f32_eq(*font_size, other.font_size)
            && f32_eq(*angle_deg, other.angle_deg)
            && *color == other.color
            && f32_eq(*opacity, other.opacity)
            && *tiled == other.tiled
    }
}

impl Default for WatermarkConfig {
    fn default() -> Self {
        Self {
            text: String::new(),
            font_size: 46.0,
            angle_deg: 35.0,
            color: [148, 163, 184],
            opacity: 0.18,
            tiled: false,
        }
    }
}

impl WatermarkConfig {
    pub fn is_active(&self) -> bool {
        !self.text.trim().is_empty() && self.opacity > 0.01
    }
}

/// 标准 OOXML 纸张列表（用于页面设置与打印工作室下拉框）
pub const PAPER_SIZES: &[(u16, &str)] = &[
    (9, "A4 (210×297 mm)"),
    (8, "A3 (297×420 mm)"),
    (11, "A5 (148×210 mm)"),
    (12, "B4 JIS (257×364 mm)"),
    (13, "B5 JIS (182×257 mm)"),
    (1, "Letter (8.5×11 in)"),
    (5, "Legal (8.5×14 in)"),
    (3, "Tabloid (11×17 in)"),
    (6, "Statement (5.5×8.5 in)"),
    (70, "A6 (105×148 mm)"),
];

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PageSetup {
    pub landscape: bool,
    /// ISO/IEC 29500 OOXML paperSize：9 = A4，8 = A3，11 = A5，1 = Letter，5 = Legal，12 = B4，13 = B5
    pub paper: u16,
    /// 缩放百分比（fit_to_page 为 false 时生效，10..=400）
    pub scale: u16,
    /// 是否「调整为 N 页宽 × M 页高」
    pub fit_to_page: bool,
    pub fit_width: u16,
    pub fit_height: u16,
    /// 边距（英寸）：左 右 上 下 页眉 页脚
    pub margins: [f32; 6],
    pub gridlines: bool,
    pub headings: bool,
    pub center_h: bool,
    pub center_v: bool,
    pub header: String,
    pub footer: String,
    /// 首页不同页眉页脚
    pub different_first_page: bool,
    pub first_header: String,
    pub first_footer: String,
    /// 奇偶页不同页眉页脚
    pub different_odd_even: bool,
    pub even_header: String,
    pub even_footer: String,
    /// 打印区域（0 基闭区间）
    pub print_area: Option<(u32, u32, u32, u32)>,
    /// Complete ordered local areas, when more than one. The first member is the
    /// editable primary. A deliberate replacement or clear supersedes the imported list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub print_area_union: Vec<(u32, u32, u32, u32)>,
    /// 顶端标题行（重复打印）：(起始行, 结束行)
    pub title_rows: Option<(u32, u32)>,
    /// 左侧标题列
    pub title_cols: Option<(u32, u32)>,
    /// 手动分页：在这些列之前分页（0 基）
    pub col_breaks: Vec<u32>,
    /// 手动分页：在这些行之前分页（0 基）
    pub row_breaks: Vec<u32>,
    /// 分页顺序：false = 先列后行（downThenOver），true = 先行后列（overThenDown）
    pub page_order_over_then_down: bool,
    /// 起始页码（None = 自动从 1 开始）
    pub first_page_number: Option<u32>,
    /// 黑白单色打印（白底黑字高对比，适合财务激光打印机）
    pub black_and_white: bool,
    /// 草稿质量（跳过背景色、图片与图表以极速校对）
    pub draft: bool,
    /// 批注打印方式：0 = 不打印，1 = 工作表末尾汇总（atEnd），2 = 如工作表所示（asDisplayed）
    pub print_comments: u8,
    /// 错误值打印方式：0 = 显示值，1 = 空白，2 = `--`，3 = `#N/A`
    pub print_errors: u8,
    /// 原生矢量水印（居中斜角或平铺）
    pub watermark: WatermarkConfig,
}

impl PartialEq for PageSetup {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            landscape,
            paper,
            scale,
            fit_to_page,
            fit_width,
            fit_height,
            margins,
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
            print_area,
            print_area_union,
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
            watermark,
        } = self;
        *landscape == other.landscape
            && *paper == other.paper
            && *scale == other.scale
            && *fit_to_page == other.fit_to_page
            && *fit_width == other.fit_width
            && *fit_height == other.fit_height
            && margins.iter().zip(other.margins.iter()).all(|(&a, &b)| f32_eq(a, b))
            && *gridlines == other.gridlines
            && *headings == other.headings
            && *center_h == other.center_h
            && *center_v == other.center_v
            && *header == other.header
            && *footer == other.footer
            && *different_first_page == other.different_first_page
            && *first_header == other.first_header
            && *first_footer == other.first_footer
            && *different_odd_even == other.different_odd_even
            && *even_header == other.even_header
            && *even_footer == other.even_footer
            && *print_area == other.print_area
            && *print_area_union == other.print_area_union
            && *title_rows == other.title_rows
            && *title_cols == other.title_cols
            && *col_breaks == other.col_breaks
            && *row_breaks == other.row_breaks
            && *page_order_over_then_down == other.page_order_over_then_down
            && *first_page_number == other.first_page_number
            && *black_and_white == other.black_and_white
            && *draft == other.draft
            && *print_comments == other.print_comments
            && *print_errors == other.print_errors
            && *watermark == other.watermark
    }
}

impl Default for PageSetup {
    fn default() -> Self {
        Self {
            landscape: false,
            paper: 9, // A4
            scale: 100,
            fit_to_page: false,
            fit_width: 0,
            fit_height: 0,
            margins: [0.7, 0.7, 0.75, 0.75, 0.3, 0.3],
            gridlines: false,
            headings: false,
            center_h: false,
            center_v: false,
            header: String::new(),
            footer: String::new(),
            different_first_page: false,
            first_header: String::new(),
            first_footer: String::new(),
            different_odd_even: false,
            even_header: String::new(),
            even_footer: String::new(),
            print_area: None,
            print_area_union: Vec::new(),
            title_rows: None,
            title_cols: None,
            col_breaks: Vec::new(),
            row_breaks: Vec::new(),
            page_order_over_then_down: false,
            first_page_number: None,
            black_and_white: false,
            draft: false,
            print_comments: 0,
            print_errors: 0,
            watermark: WatermarkConfig::default(),
        }
    }
}

/// 标准 ISO/IEC 29500 纸张尺寸（毫米，纵向 `(宽, 高)`）
pub fn paper_mm(paper: u16) -> (f32, f32) {
    match paper {
        1 => (215.9, 279.4),  // Letter
        3 => (279.4, 431.8),  // Tabloid
        4 => (431.8, 279.4),  // Ledger
        5 => (215.9, 355.6),  // Legal
        6 => (139.7, 215.9),  // Statement
        7 => (184.15, 266.7), // Executive
        8 => (297.0, 420.0),  // A3
        9 | 10 => (210.0, 297.0), // A4 / A4 Small
        11 => (148.0, 210.0), // A5
        12 => (257.0, 364.0), // B4 (JIS)
        13 => (182.0, 257.0), // B5 (JIS)
        70 => (105.0, 148.0), // A6
        _ => (210.0, 297.0),
    }
}

/// 纸张尺寸（PDF 点，1 in = 72 pt，纵向 `(宽, 高)`）
pub fn paper_pt(paper: u16) -> (f32, f32) {
    let (w_mm, h_mm) = paper_mm(paper);
    let k = 72.0 / 25.4;
    (w_mm * k, h_mm * k)
}

impl PageSetup {
    pub fn paper_label(&self) -> &'static str {
        match self.paper {
            1 => "Letter",
            3 => "Tabloid",
            4 => "Ledger",
            5 => "Legal",
            6 => "Statement",
            7 => "Executive",
            8 => "A3",
            9 | 10 => "A4",
            11 => "A5",
            12 => "B4",
            13 => "B5",
            70 => "A6",
            _ => "A4",
        }
    }

    /// 可打印区域（像素，96 DPI），已扣掉边距
    pub fn printable_px(&self) -> (f32, f32) {
        let (mut w_mm, mut h_mm) = paper_mm(self.paper);
        if self.landscape {
            std::mem::swap(&mut w_mm, &mut h_mm);
        }
        let mm_to_px = 96.0 / 25.4;
        let w = w_mm * mm_to_px - (self.margins[0] + self.margins[1]) * 96.0;
        let h = h_mm * mm_to_px - (self.margins[2] + self.margins[3]) * 96.0;
        (w.max(80.0), h.max(80.0))
    }

    /// 整页尺寸（像素，96 DPI）
    pub fn page_px(&self) -> (f32, f32) {
        let (mut w_mm, mut h_mm) = paper_mm(self.paper);
        if self.landscape {
            std::mem::swap(&mut w_mm, &mut h_mm);
        }
        let k = 96.0 / 25.4;
        (w_mm * k, h_mm * k)
    }

    /// 打印内容区的像素尺寸（有打印区域按打印区域，否则按已用区域；剔除隐藏行列）
    pub fn content_px(&self, sheet: &Sheet) -> (f32, f32) {
        if self.print_areas().len() > 1 {
            return self.print_areas().iter().fold(
                (1.0f32, 1.0f32),
                |(w, h), &(r1, c1, r2, c2)| {
                    (
                        w.max(cols_width(sheet, c1, c2)),
                        h.max(rows_height(sheet, r1, r2)),
                    )
                },
            );
        }
        let rect = match self.print_area {
            Some(r) => Some(r),
            None => sheet.used_bounds(),
        };
        match rect {
            Some((r1, c1, r2, c2)) => (
                cols_width(sheet, c1, c2).max(1.0),
                rows_height(sheet, r1, r2).max(1.0),
            ),
            None => (1.0, 1.0),
        }
    }

    /// 缩放系数。fit_to_page 时按「宽 N 页 / 高 M 页」两个方向分别算，取更小的那个；
    /// 页数为 0 表示该方向不限（Excel 的「自动」）。只缩不放，上限 100%。
    pub fn scale_factor(&self, sheet: &Sheet) -> f32 {
        if self.fit_to_page {
            let (pw, ph) = self.printable_px();
            let (aw, ah) = self.content_px(sheet);
            let mut best = f32::INFINITY;
            if self.fit_width > 0 && aw > 0.0 {
                best = best.min(pw * self.fit_width as f32 / aw);
            }
            if self.fit_height > 0 && ah > 0.0 {
                best = best.min(ph * self.fit_height as f32 / ah);
            }
            if best.is_finite() {
                best.clamp(0.1, 1.0)
            } else {
                1.0
            }
        } else {
            (self.scale as f32 / 100.0).clamp(0.1, 4.0)
        }
    }

    /// 取出第 `page_no`（1 基）页对应的页眉与页脚原始模板串
    pub fn header_footer_for_page(&self, page_no_1based: usize) -> (&str, &str) {
        if self.different_first_page && page_no_1based == 1 {
            return (&self.first_header, &self.first_footer);
        }
        if self.different_odd_even && page_no_1based.is_multiple_of(2) {
            return (&self.even_header, &self.even_footer);
        }
        (&self.header, &self.footer)
    }
}

#[inline]
pub(crate) fn axis_segment_at(
    axis: &crate::layout::Axis,
    h1: &[(u32, u32)],
    h2: &[(u32, u32)],
    pos: u32,
    max_end: u32,
) -> (u32, f32) {
    let k1 = h1.partition_point(|&(lo, _)| lo <= pos);
    if k1 > 0 && pos <= h1[k1 - 1].1 {
        return (h1[k1 - 1].1.min(max_end), 0.0);
    }
    let next_h1 = h1.get(k1).map_or(u32::MAX, |&(lo, _)| lo);

    let k2 = h2.partition_point(|&(lo, _)| lo <= pos);
    if k2 > 0 && pos <= h2[k2 - 1].1 {
        return (h2[k2 - 1].1.min(max_end), 0.0);
    }
    let next_h2 = h2.get(k2).map_or(u32::MAX, |&(lo, _)| lo);

    let spans = axis.spans();
    let ks = spans.partition_point(|s| s.start <= pos);
    let (span_end, sz) = if ks > 0 && pos <= spans[ks - 1].end {
        (spans[ks - 1].end, spans[ks - 1].size)
    } else {
        let next_s = spans.get(ks).map_or(u32::MAX, |s| s.start);
        (next_s - 1, axis.size(pos))
    };
    let seg_end = max_end
        .min(span_end)
        .min(next_h1 - 1)
        .min(next_h2 - 1);
    (seg_end, sz)
}

pub(crate) fn sum_axis_px(
    axis: &crate::layout::Axis,
    h1: &[(u32, u32)],
    h2: &[(u32, u32)],
    lo: u32,
    hi: u32,
) -> f32 {
    if lo > hi {
        return 0.0;
    }
    let mut total = 0.0f64;
    let mut pos = lo;
    while pos <= hi {
        let (seg_end, sz) = axis_segment_at(axis, h1, h2, pos, hi);
        total += (seg_end - pos + 1) as f64 * f64::from(sz);
        match seg_end.checked_add(1) {
            Some(next) => pos = next,
            None => break,
        }
    }
    total as f32
}

fn rows_height(sheet: &Sheet, r1: u32, r2: u32) -> f32 {
    sum_axis_px(
        &sheet.rows,
        sheet.hidden_rows.intervals(),
        sheet.hidden_rows_user.intervals(),
        r1,
        r2,
    )
}

fn cols_width(sheet: &Sheet, c1: u32, c2: u32) -> f32 {
    sum_axis_px(&sheet.cols, sheet.hidden_cols.intervals(), &[], c1, c2)
}

fn compute_axis_breaks(
    axis: &crate::layout::Axis,
    h1: &[(u32, u32)],
    h2: &[(u32, u32)],
    raw_breaks: &[u32],
    lo: u32,
    hi: u32,
    usable: f32,
) -> Vec<PageBreak> {
    if lo > hi {
        return Vec::new();
    }
    let owned_breaks: Vec<u32>;
    let sorted_breaks: &[u32] = if raw_breaks.windows(2).all(|w| w[0] < w[1]) {
        raw_breaks
    } else {
        let mut v = raw_breaks.to_vec();
        v.sort_unstable();
        v.dedup();
        owned_breaks = v;
        &owned_breaks
    };

    let mut out = Vec::new();
    let mut acc = 0.0f32;
    let mut cum = 0.0f32;
    let mut pos = lo;
    let mut brk_i = sorted_breaks.partition_point(|&b| b <= lo);

    while pos <= hi {
        while brk_i < sorted_breaks.len() && sorted_breaks[brk_i] < pos {
            brk_i += 1;
        }
        if pos > lo && sorted_breaks.get(brk_i) == Some(&pos) {
            let (_, sz) = axis_segment_at(axis, h1, h2, pos, pos);
            record_break(&mut out, pos, cum, true);
            acc = sz;
            cum += sz;
            brk_i += 1;
            match pos.checked_add(1) {
                Some(next) => pos = next,
                None => break,
            }
            continue;
        }
        let next_brk_limit = sorted_breaks
            .get(brk_i)
            .map_or(hi, |&b| b.saturating_sub(1).min(hi));
        let (seg_end, sz) = axis_segment_at(axis, h1, h2, pos, next_brk_limit);
        if sz <= 0.0 {
            match seg_end.checked_add(1) {
                Some(next) => pos = next,
                None => break,
            }
            continue;
        }

        // Uniform visible segment [pos..=seg_end] with item size `sz > 0` and no manual breaks.
        while pos <= seg_end {
            if acc > 0.0 && acc + sz > usable {
                record_break(&mut out, pos, cum, false);
                acc = sz;
                cum += sz;
                match pos.checked_add(1) {
                    Some(next) => pos = next,
                    None => return out,
                }
                continue;
            }
            let rem = seg_end - pos + 1;
            if rem >= 4 && sz <= usable {
                let avail = (usable - acc).max(0.0);
                let jump = ((avail / sz).floor() as u32)
                    .min(rem)
                    .saturating_sub(1);
                if jump > 0 {
                    let delta = jump as f32 * sz;
                    acc += delta;
                    cum += delta;
                    pos += jump;
                }
            }
            while pos <= seg_end {
                if acc + sz > usable && acc > 0.0 {
                    record_break(&mut out, pos, cum, false);
                    acc = sz;
                    cum += sz;
                    match pos.checked_add(1) {
                        Some(next) => pos = next,
                        None => return out,
                    }
                    break;
                }
                acc += sz;
                cum += sz;
                match pos.checked_add(1) {
                    Some(next) => pos = next,
                    None => return out,
                }
            }
        }
    }
    out
}

/// 坐标用于打印，原始行列号用于显示和拖动。隐藏行列会让多个分页符重合。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageBreak {
    pub index: u32,
    pub offset: f32,
    pub manual: bool,
    pub collapsed: bool,
}

fn record_break(out: &mut Vec<PageBreak>, index: u32, offset: f32, manual: bool) {
    if let Some(last) = out.last_mut().filter(|b| (offset - b.offset).abs() < 0.5) {
        last.collapsed = true;
        if manual && !last.manual {
            last.index = index;
            last.manual = true;
        }
        return;
    }
    out.push(PageBreak { index, offset, manual, collapsed: false });
}

/// 分页线位置（内容坐标，未缩放）：返回竖线 x 列表与横线 y 列表
pub fn page_breaks(sheet: &Sheet) -> (Vec<f32>, Vec<f32>) {
    let (xs, ys) = page_break_records(sheet);
    let offsets = |v: Vec<PageBreak>| v.into_iter().map(|b| b.offset).collect();
    (offsets(xs), offsets(ys))
}

pub fn page_break_records(sheet: &Sheet) -> (Vec<PageBreak>, Vec<PageBreak>) {
    let ps = &sheet.page;
    let (pw, ph) = ps.printable_px();
    let scale = ps.scale_factor(sheet);
    let usable_w = pw / scale;
    let usable_h = ph / scale;

    let (r1, c1, r2, c2) = match ps.print_area.or_else(|| sheet.used_bounds()) {
        Some((ar1, ac1, ar2, ac2)) => {
            if (ar2.saturating_sub(ar1) as u64 + 1) * (ac2.saturating_sub(ac1) as u64 + 1) > 500_000 {
                if let Some((_, _, ur2, uc2)) = sheet.used_bounds() {
                    (ar1, ac1, ar2.min(ur2.max(ar1)), ac2.min(uc2.max(ac1)))
                } else {
                    return (Vec::new(), Vec::new());
                }
            } else {
                (ar1, ac1, ar2, ac2)
            }
        }
        None => return (Vec::new(), Vec::new()),
    };

    let xs = compute_axis_breaks(
        &sheet.cols,
        sheet.hidden_cols.intervals(),
        &[],
        &ps.col_breaks,
        c1,
        c2,
        usable_w,
    );
    let ys = compute_axis_breaks(
        &sheet.rows,
        sheet.hidden_rows.intervals(),
        sheet.hidden_rows_user.intervals(),
        &ps.row_breaks,
        r1,
        r2,
        usable_h,
    );
    (xs, ys)
}

// ---------------------------------------------------------------------------
// XML 解析
// ---------------------------------------------------------------------------

use quick_xml::events::Event;
use quick_xml::Reader;

/// 解析工作表里的页面设置（pageSetup / pageMargins / printOptions / headerFooter / breaks）
pub fn parse_page_setup(xml: &str) -> PageSetup {
    let mut ps = PageSetup::default();
    let mut r = Reader::from_str(xml);
    let mut hf_slot: u8 = 0; // 1=oddH, 2=oddF, 3=firstH, 4=firstF, 5=evenH, 6=evenF
    let mut buf = String::new();
    let mut fit_flag = None;
    let mut saw_fit_width = false;
    let mut saw_fit_height = false;
    let mut use_first_page_num = false;
    let mut parsed_first_page_num: Option<u32> = None;

    loop {
        match r.read_event() {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) => {
                let nm = e.name();
                let name = nm.as_ref();
                if name.ends_with("pageSetUpPr") {
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "fitToPage" {
                            let v = a.value.to_string();
                            fit_flag = match v.as_str() {
                                "0" | "false" => Some(false),
                                "1" | "true" => Some(true),
                                _ => None,
                            };
                        }
                    }
                } else if name.ends_with("pageSetup") {
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        match k {
                            "orientation" => ps.landscape = v == "landscape",
                            "paperSize" => ps.paper = v.parse().unwrap_or(9),
                            "scale" => ps.scale = v.parse().unwrap_or(100),
                            "fitToWidth" => {
                                ps.fit_width = v.parse().unwrap_or(0);
                                saw_fit_width = true;
                            }
                            "fitToHeight" => {
                                ps.fit_height = v.parse().unwrap_or(0);
                                saw_fit_height = true;
                            }
                            "pageOrder" => {
                                ps.page_order_over_then_down = v == "overThenDown";
                            }
                            "blackAndWhite" => {
                                ps.black_and_white = v == "1" || v == "true";
                            }
                            "draft" => {
                                ps.draft = v == "1" || v == "true";
                            }
                            "useFirstPageNumber" => {
                                use_first_page_num = v == "1" || v == "true";
                            }
                            "firstPageNumber" => {
                                parsed_first_page_num = v.parse::<u32>().ok();
                            }
                            "cellComments" => {
                                ps.print_comments = match v.as_str() {
                                    "atEnd" => 1,
                                    "asDisplayed" => 2,
                                    _ => 0,
                                };
                            }
                            "errors" => {
                                ps.print_errors = match v.as_str() {
                                    "blank" => 1,
                                    "dash" => 2,
                                    "NA" => 3,
                                    _ => 0,
                                };
                            }
                            _ => {}
                        }
                    }
                } else if name.ends_with("pageMargins") {
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        let val = v.parse().unwrap_or(0.0);
                        match k {
                            "left" => ps.margins[0] = val,
                            "right" => ps.margins[1] = val,
                            "top" => ps.margins[2] = val,
                            "bottom" => ps.margins[3] = val,
                            "header" => ps.margins[4] = val,
                            "footer" => ps.margins[5] = val,
                            _ => {}
                        }
                    }
                } else if name.ends_with("printOptions") {
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        let on = v == "1" || v == "true";
                        match k {
                            "gridLines" => ps.gridlines = on,
                            "headings" => ps.headings = on,
                            "horizontalCentered" => ps.center_h = on,
                            "verticalCentered" => ps.center_v = on,
                            _ => {}
                        }
                    }
                } else if name.ends_with("headerFooter") {
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = a.value.to_string();
                        let on = v == "1" || v == "true";
                        match k {
                            "differentFirst" => ps.different_first_page = on,
                            "differentOddEven" => ps.different_odd_even = on,
                            _ => {}
                        }
                    }
                } else if name.ends_with("oddHeader") {
                    hf_slot = 1;
                    buf.clear();
                } else if name.ends_with("oddFooter") {
                    hf_slot = 2;
                    buf.clear();
                } else if name.ends_with("firstHeader") {
                    hf_slot = 3;
                    buf.clear();
                } else if name.ends_with("firstFooter") {
                    hf_slot = 4;
                    buf.clear();
                } else if name.ends_with("evenHeader") {
                    hf_slot = 5;
                    buf.clear();
                } else if name.ends_with("evenFooter") {
                    hf_slot = 6;
                    buf.clear();
                } else if name.ends_with("watermark") {
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        match k {
                            "text" => ps.watermark.text = v,
                            "size" => ps.watermark.font_size = v.parse().unwrap_or(46.0),
                            "angle" => ps.watermark.angle_deg = v.parse().unwrap_or(35.0),
                            "opacity" => ps.watermark.opacity = v.parse().unwrap_or(0.18),
                            "tiled" => ps.watermark.tiled = v == "1" || v == "true",
                            "color" => {
                                if v.len() == 6
                                    && let Ok(n) = u32::from_str_radix(&v, 16)
                                {
                                    ps.watermark.color =
                                        [(n >> 16) as u8, (n >> 8) as u8, n as u8];
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if hf_slot != 0 {
                    let raw: &str = &t;
                    buf.push_str(&crate::model::xml_unescape(raw));
                }
            }
            Ok(Event::End(e)) => {
                let nm = e.name();
                let name = nm.as_ref();
                let trimmed = || buf.trim().to_string();
                if name.ends_with("oddHeader") {
                    ps.header = trimmed();
                    hf_slot = 0;
                } else if name.ends_with("oddFooter") {
                    ps.footer = trimmed();
                    hf_slot = 0;
                } else if name.ends_with("firstHeader") {
                    ps.first_header = trimmed();
                    hf_slot = 0;
                } else if name.ends_with("firstFooter") {
                    ps.first_footer = trimmed();
                    hf_slot = 0;
                } else if name.ends_with("evenHeader") {
                    ps.even_header = trimmed();
                    hf_slot = 0;
                } else if name.ends_with("evenFooter") {
                    ps.even_footer = trimmed();
                    hf_slot = 0;
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if hf_slot != 0 {
                    let nm: String = e.into_inner().to_string();
                    buf.push_str(&crate::model::resolve_entity(&nm));
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    if use_first_page_num {
        ps.first_page_number = parsed_first_page_num;
    }
    if fit_flag == Some(true) {
        if !saw_fit_width {
            ps.fit_width = 1;
        }
        if !saw_fit_height {
            ps.fit_height = 1;
        }
    }
    ps.fit_to_page = fit_flag.unwrap_or(ps.fit_width > 0 || ps.fit_height > 0);
    let [rows, cols] = crate::patch::read_manual_breaks(xml);
    ps.row_breaks = rows;
    ps.col_breaks = cols;
    ps
}

type Rect = (u32, u32, u32, u32);

impl PageSetup {
    /// All active areas in file/printing order. Older callers can set the
    /// primary area only; do not attach a stale tail to a different primary.
    pub fn print_areas(&self) -> &[(u32, u32, u32, u32)] {
        if self.print_area_union.len() > 1
            && self.print_area_union.first().copied() == self.print_area
        {
            &self.print_area_union
        } else {
            self.print_area.as_slice()
        }
    }
    pub fn replace_print_area(&mut self, rect: Option<(u32, u32, u32, u32)>) {
        self.print_area = rect;
        self.print_area_union.clear();
    }

    /// Structural edits map every area, including when the first one is
    /// untouched or removed. Keep the common single-area path allocation-free.
    pub(crate) fn remap_print_areas(&mut self, mut map: impl FnMut(Rect) -> Option<Rect>) -> bool {
        if self.print_areas().len() <= 1 {
            let next = self.print_area.and_then(map);
            let changed = self.print_area != next;
            self.replace_print_area(next);
            return changed;
        }
        let mut changed = false;
        self.print_area_union.retain_mut(|area| match map(*area) {
            Some(next) => {
                changed |= next != *area;
                *area = next;
                true
            }
            None => {
                changed = true;
                false
            }
        });
        self.print_area = self.print_area_union.first().copied();
        if self.print_area_union.len() <= 1 {
            self.print_area_union.clear();
        }
        changed
    }
}

// Commas inside quoted sheet names and escaped single quotes are not separators.
fn print_parts(text: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    text.split(move |ch: char| {
        if ch == '\'' {
            quoted = !quoted;
        }
        !quoted && ch == ','
    })
}

pub(crate) fn print_area_list(text: &str, owner: Option<&str>) -> Option<Vec<Rect>> {
    let refs = text.trim().strip_prefix('=').unwrap_or(text.trim());
    print_parts(refs)
        .map(|raw| {
            let raw = raw.trim();
            if let (Some(expected), Some((prefix, _))) = (owner, raw.rsplit_once('!')) {
                let prefix = prefix.trim();
                let decoded = prefix
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .map(|s| s.replace("''", "'"));
                if !decoded
                    .as_deref()
                    .unwrap_or(prefix)
                    .eq_ignore_ascii_case(expected)
                {
                    return None;
                }
            }
            parse_ref_rect(raw).or_else(|| {
                let tail = raw.rsplit_once('!').map_or(raw, |(_, t)| t);
                let (r, c) = crate::a1::parse_cell(&tail.replace('$', ""))?;
                Some((r, c, r, c))
            })
        })
        .collect()
}

/// 从文件里读每张表的打印区域/标题（key = 工作表序号），单遍解析 workbook.xml。
pub fn load_defined_names(
    path: &std::path::Path,
) -> std::collections::HashMap<u32, (Option<Rect>, Option<(u32, u32)>, Option<(u32, u32)>)> {
    let Ok(file) = std::fs::File::open(path) else {
        return std::collections::HashMap::new();
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return std::collections::HashMap::new();
    };
    let Some(xml) = crate::fixups::read_zip_part_string_limited(
        &mut zip,
        "xl/workbook.xml",
        crate::fixups::MAX_META_PART_BYTES,
    ) else {
        return std::collections::HashMap::new();
    };
    parse_all_defined_names(&xml)
}

/// 单遍解析 `workbook.xml` 里所有工作表的打印区域与打印标题行/列。
pub fn parse_all_defined_names(
    xml: &str,
) -> std::collections::HashMap<u32, (Option<Rect>, Option<(u32, u32)>, Option<(u32, u32)>)> {
    all_page_names(xml)
        .into_iter()
        .map(|(i, (a, rows, cols, _))| (i, (a, rows, cols)))
        .collect()
}

type PageNames = (
    Option<Rect>,
    Option<(u32, u32)>,
    Option<(u32, u32)>,
    Vec<Rect>,
);

pub(crate) fn all_page_names(xml: &str) -> std::collections::HashMap<u32, PageNames> {
    #[cfg(test)]
    record_print_scan(xml);
    let mut out = std::collections::HashMap::<u32, PageNames>::new();
    let mut sheet_names = Vec::new();
    if !xml.contains("definedName") {
        return out;
    }
    use quick_xml::{NsReader, name::ResolveResult};
    let mut r = NsReader::from_str(xml);
    let mut sheet_count = 0u32;
    let mut namespace = None;
    let mut depth = 0usize;
    let mut in_sheets = false;
    let mut in_names = false;
    let mut current = None;
    let mut text = String::new();
    while let Ok((ns, event)) = r.read_resolved_event() {
        let uri = match ns {
            ResolveResult::Bound(n) => Some(n.0),
            ResolveResult::Unbound => Some(""),
            ResolveResult::Unknown(_) => None,
        };
        let main = uri.is_some() && uri == namespace.as_deref();
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(e) | Event::Empty(e) => {
                let tag = e.local_name();
                let local = tag.as_ref();
                match depth {
                    0 if local == "workbook" => namespace = uri.map(str::to_owned),
                    1 => {
                        in_sheets = main && local == "sheets";
                        in_names = main && local == "definedNames";
                    }
                    2 if main && in_sheets && local == "sheet" => {
                        sheet_count += 1;
                        sheet_names.push(
                            e.attributes()
                                .flatten()
                                .find(|a| a.key.as_ref() == "name")
                                .map(|a| crate::model::xml_unescape(&a.value).to_string()),
                        );
                    }
                    2 if main && in_names && local == "definedName" && !empty => {
                        let mut area = None;
                        let mut sheet = None;
                        for a in e.attributes().flatten() {
                            match a.key.as_ref() {
                                "name" => {
                                    let raw = crate::model::xml_unescape(&a.value);
                                    let name = crate::lambda_optional::unprefix(&raw, "_xlnm.")
                                        .unwrap_or(&raw);
                                    if name.eq_ignore_ascii_case("Print_Area") {
                                        area = Some(true);
                                    } else if name.eq_ignore_ascii_case("Print_Titles") {
                                        area = Some(false);
                                    }
                                }
                                "localSheetId" => sheet = a.value.parse::<u32>().ok(),
                                _ => {}
                            }
                        }
                        current = sheet.zip(area);
                        text.clear();
                    }
                    _ => {}
                }
                depth += usize::from(!empty);
            }
            Event::Text(t) if current.is_some() && depth == 3 => text.push_str(t.as_ref()),
            Event::CData(t) if current.is_some() && depth == 3 => text.push_str(t.as_ref()),
            Event::GeneralRef(e) if current.is_some() && depth == 3 => {
                text.push_str(&crate::model::resolve_entity(e.as_ref().as_ref()));
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 2 && let Some((sheet, area)) = current.take() {
                    let entry = out.entry(sheet).or_default();
                    if area {
                        let owner = sheet_names.get(sheet as usize).and_then(Option::as_deref);
                        if let Some(mut areas) = print_area_list(&text, owner) {
                            entry.0 = areas.first().copied();
                            if areas.len() <= 1 {
                                areas.clear();
                            }
                            entry.3 = areas;
                        }
                    } else {
                        for part in print_parts(&text) {
                            if let Some(rect) = parse_ref_rect(part.trim()) {
                                if rect.3 == 16_383 {
                                    entry.1 = Some((rect.0, rect.2));
                                } else if rect.2 == 1_048_575 {
                                    entry.2 = Some((rect.1, rect.3));
                                }
                            }
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    out.retain(|&idx, (a, rows, cols, _)| {
        (sheet_count == 0 || idx < sheet_count)
            && (a.is_some() || rows.is_some() || cols.is_some())
    });
    out
}

/// 从 workbook.xml 的 definedNames 里取某张表的打印区域/标题行/标题列
pub fn parse_defined_names(
    xml: &str,
    sheet_index: u32,
) -> (Option<Rect>, Option<(u32, u32)>, Option<(u32, u32)>) {
    parse_all_defined_names(xml).remove(&sheet_index).unwrap_or_default()
}

/// "'表名'!$A$1:$F$20" → (0,0,19,5)；也支持整行 `$1:$2` 和整列 `$A:$A`
fn parse_ref_rect(s: &str) -> Option<(u32, u32, u32, u32)> {
    let tail = match s.rsplit_once('!') {
        Some((_, t)) => t,
        None => s,
    };
    let t = tail.replace('$', "");
    let (a, b) = t.split_once(':')?;
    let a = a.trim();
    let b = b.trim();
    if a.chars().all(|c| c.is_ascii_digit()) && b.chars().all(|c| c.is_ascii_digit()) {
        let r1: u32 = a.parse().ok()?;
        let r2: u32 = b.parse().ok()?;
        if r1.max(r2) > crate::sync::MAX_ROWS {
            return None;
        }
        return Some((
            r1.min(r2).saturating_sub(1),
            0,
            r2.max(r1).saturating_sub(1),
            16_383,
        ));
    }
    if a.chars().all(|c| c.is_ascii_alphabetic()) && b.chars().all(|c| c.is_ascii_alphabetic()) {
        let c1 = crate::a1::parse_cell(&format!("{a}1"))?.1;
        let c2 = crate::a1::parse_cell(&format!("{b}1"))?.1;
        return Some((0, c1.min(c2), 1_048_575, c1.max(c2)));
    }
    let pa = crate::a1::parse_cell(a)?;
    let pb = crate::a1::parse_cell(b)?;
    Some((
        pa.0.min(pb.0),
        pa.1.min(pb.1),
        pa.0.max(pb.0),
        pa.1.max(pb.1),
    ))
}

#[cfg(test)]
mod xml_tests {
    use super::*;

    #[test]
    fn parses_page_setup() {
        let xml = "<worksheet><printOptions gridLines=\"1\" headings=\"1\" horizontalCentered=\"1\"/><pageMargins left=\"0.5\" right=\"0.4\" top=\"0.6\" bottom=\"0.7\" header=\"0.2\" footer=\"0.25\"/><pageSetup orientation=\"landscape\" paperSize=\"8\" scale=\"85\" fitToWidth=\"1\" fitToHeight=\"0\" pageOrder=\"overThenDown\" blackAndWhite=\"1\" draft=\"1\" useFirstPageNumber=\"1\" firstPageNumber=\"5\" cellComments=\"atEnd\" errors=\"dash\"/><headerFooter differentFirst=\"1\" differentOddEven=\"1\"><oddHeader>&amp;C页眉</oddHeader><oddFooter>&amp;C页脚</oddFooter><firstHeader>&amp;C首页眉</firstHeader><evenFooter>&amp;R偶页脚</evenFooter></headerFooter></worksheet>";
        let ps = parse_page_setup(xml);
        assert!(ps.landscape);
        assert_eq!(ps.paper, 8);
        assert_eq!(ps.scale, 85);
        assert!(ps.fit_to_page);
        assert_eq!(ps.margins[0], 0.5);
        assert!(ps.gridlines && ps.headings && ps.center_h);
        assert_eq!(ps.header, "&C页眉");
        assert_eq!(ps.footer, "&C页脚");
        assert!(ps.page_order_over_then_down);
        assert!(ps.black_and_white && ps.draft);
        assert_eq!(ps.first_page_number, Some(5));
        assert_eq!(ps.print_comments, 1);
        assert_eq!(ps.print_errors, 2);
        assert!(ps.different_first_page && ps.different_odd_even);
        assert_eq!(ps.first_header, "&C首页眉");
        assert_eq!(ps.even_footer, "&R偶页脚");
    }

    #[test]
    fn parses_defined_names() {
        let xml = "<workbook><definedNames><definedName name=\"_xlnm.Print_Area\" localSheetId=\"0\">'数据'!$A$1:$F$20</definedName><definedName name=\"_xlnm.Print_Titles\" localSheetId=\"0\">'数据'!$1:$2,'数据'!$A:$A</definedName></definedNames></workbook>";
        let (area, rows, cols) = parse_defined_names(xml, 0);
        assert_eq!(area, Some((0, 0, 19, 5)));
        assert_eq!(rows, Some((0, 1)));
        assert_eq!(cols, Some((0, 0)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Value};

    fn sheet() -> Sheet {
        let mut s = Sheet::new("T");
        for r in 0..100u32 {
            for c in 0..12u32 {
                s.set(
                    r,
                    c,
                    Cell {
                        value: Value::Number(r as f64 + c as f64),
                        formula: None,
                    },
                );
            }
        }
        s
    }

    #[test]
    fn a4_portrait_printable() {
        let ps = PageSetup::default();
        let (w, h) = ps.printable_px();
        assert!((w - 660.0).abs() < 12.0, "宽 {w}");
        assert!((h - 978.0).abs() < 16.0, "高 {h}");
        let (pw, ph) = ps.page_px();
        assert!(pw < ph, "A4 竖版应是窄高：{pw}x{ph}");
    }

    #[test]
    fn landscape_swaps() {
        let mut ps = PageSetup::default();
        let (pw0, ph0) = ps.page_px();
        ps.landscape = true;
        let (pw1, ph1) = ps.page_px();
        assert!((pw1 - ph0).abs() < 0.5 && (ph1 - pw0).abs() < 0.5);
        assert!(pw1 > ph1);
    }

    #[test]
    fn page_breaks_split_long_table() {
        let s = sheet();
        let (xs, ys) = page_breaks(&s);
        assert!(!ys.is_empty(), "100 行 22px 应该分成多页");
        assert!(!xs.is_empty(), "12 列 104px 在 A4 竖版应分成多页");
        assert!(ys[0] > 800.0 && ys[0] < 1000.0, "{ys:?}");
    }

    #[test]
    fn manual_row_break_is_included() {
        let mut s = sheet();
        s.page.row_breaks = vec![5];
        let (_, ys) = page_breaks(&s);
        let want = s.rows.pos(5) - s.rows.pos(0);
        assert!(
            ys.iter().any(|y| (y - want).abs() < 0.6),
            "手动分页应出现在 {want} 附近：{ys:?}"
        );
    }

    #[test]
    fn fit_to_page_shrinks_scale() {
        let mut ps = PageSetup::default();
        let s = sheet();
        let a = ps.scale_factor(&s);
        assert!((a - 1.0).abs() < 0.01, "100% 缩放");
        ps.fit_to_page = true;
        ps.fit_width = 1;
        let b = ps.scale_factor(&s);
        assert!(b < 1.0, "调整为 1 页宽应缩小: {b}");
        assert!(b > 0.1);
    }

    #[test]
    fn fit_parsing_keeps_auto_direction() {
        let ps = parse_page_setup(
            "<worksheet><pageSetup fitToWidth=\"1\" fitToHeight=\"0\"/></worksheet>",
        );
        assert!(ps.fit_to_page);
        assert_eq!(ps.fit_width, 1);
        assert_eq!(ps.fit_height, 0, "0 是高度自动，不能当成 0 页");
        let ps2 = parse_page_setup(
            "<worksheet><pageSetup fitToWidth=\"0\" fitToHeight=\"0\" scale=\"80\"/></worksheet>",
        );
        assert!(!ps2.fit_to_page, "两个方向都自动时不是 fit-to-page");
        assert_eq!(ps2.scale, 80);
    }

    #[test]
    fn two_pages_wide_is_looser_than_one() {
        let s = sheet();
        let mut ps = PageSetup::default();
        ps.fit_to_page = true;
        ps.fit_width = 1;
        let one = ps.scale_factor(&s);
        ps.fit_width = 2;
        let two = ps.scale_factor(&s);
        assert!(two > one + 0.1, "2 页宽应更宽松: {one} -> {two}");
        assert!(two <= 1.0);
    }

    #[test]
    fn fit_height_limits_scale() {
        let s = sheet();
        let mut ps = PageSetup::default();
        ps.fit_to_page = true;
        ps.fit_width = 0;
        ps.fit_height = 1;
        let by_h = ps.scale_factor(&s);
        assert!(by_h < 1.0, "100 行必须缩到一页: {by_h}");
    }

    #[test]
    fn page_breaks_and_parse_all_defined_names_handle_large_filtered_sheets() {
        let mut s = Sheet::new("Big");
        s.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        s.set(999_999, 3, Cell { value: Value::Number(2.0), formula: None });
        s.hidden_rows = vec![(20, 999_989)].into();
        let t0 = std::time::Instant::now();
        let (xs, ys) = page_breaks(&s);
        assert!(t0.elapsed().as_secs_f64() * 1000.0 < 20.0);
        assert!(xs.is_empty());
        assert!(ys.is_empty(), "30 visible rows fit on 1 page: {ys:?}");

        let xml = r#"<workbook><sheets><sheet name="A"/><sheet name="B"/></sheets>
            <definedNames>
              <definedName name="_xlnm.Print_Area" localSheetId="0">'A'!$A$1:$D$10</definedName>
              <definedName name="_xlnm.Print_Titles" localSheetId="1">'B'!$1:$2,'B'!$A:$B</definedName>
            </definedNames></workbook>"#;
        let map = parse_all_defined_names(xml);
        assert_eq!(map.get(&0), Some(&(Some((0, 0, 9, 3)), None, None)));
        assert_eq!(map.get(&1), Some(&(None, Some((0, 1)), Some((0, 1)))));
    }
}

#[cfg(test)]
mod fit_flag_tests {
    use super::*;

    #[test]
    fn excel_fit_flag_without_fit_width_means_one_page_wide() {
        let xml = "<worksheet><sheetPr><pageSetUpPr fitToPage=\"1\"/></sheetPr>\
            <pageSetup paperSize=\"9\" fitToHeight=\"0\" orientation=\"landscape\"/>\
            </worksheet>";
        let ps = parse_page_setup(xml);
        assert!(ps.landscape);
        assert!(ps.fit_to_page);
        assert_eq!(ps.fit_width, 1, "Excel 省略默认的 fitToWidth=1");
        assert_eq!(ps.fit_height, 0, "fitToHeight=0 是自动");
    }
}

// Count every visit to the single parser, including negative checks.
#[cfg(test)]
std::thread_local! {
    static PRINT_SCAN_COUNT: std::cell::Cell<(usize,usize)> = const {std::cell::Cell::new((0,0))};
}
#[cfg(test)]
fn record_print_scan(xml: &str) {
    PRINT_SCAN_COUNT.with(|v| {
        let (count, n) = v.get();
        v.set((count + 1, n + xml.len()));
    });
}
#[cfg(test)]
pub(crate) fn take_print_scan_count() -> (usize, usize) {
    PRINT_SCAN_COUNT.with(|v| v.replace((0, 0)))
}

#[cfg(test)]
mod m5p2c_q;
