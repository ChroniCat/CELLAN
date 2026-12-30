//! 迷你图（sparkline）：画在单元格里的折线 / 柱形 / 盈亏小图。
//!
//! 存储位置按 OOXML 的 x14 扩展：工作表 `<extLst>` 里 `uri="{05C60535-1F16-4fd2-B633-F4F36F0B64E0}"`
//! 的 `<x14:sparklineGroups>`，每个 `<x14:sparklineGroup>` 带一组格式 + 若干
//! `<x14:sparkline><xm:f>数据引用</xm:f><xm:sqref>锚点格</xm:sqref></x14:sparkline>`。
//! 本机 Excel 365 造样本实测出来的结构（见 docs/native-rewrite.md 那一轮记录）：
//!
//! - 折线：不写 `type`；柱形：`type="column"`；盈亏：`type="stacked" negative="1"`
//! - 颜色 8 项固定顺序 colorSeries/colorNegative/colorAxis/colorMarkers/
//!   colorFirst/colorLast/colorHigh/colorLow，ARGB 十六进制
//! - `xr2:uid` 是 Excel 自己用的 GUID，可省（省了 Excel 也照常打开）
//!
//! 模型按「一个锚点一条迷你图」拍平：Excel 的分组只是共享格式，读进来再按
//! 相同格式重新分组写回去，语义等价，改一条不会连带改别的。

use std::path::Path;

/// 迷你图类型
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SparkKind {
    #[default]
    Line,
    Column,
    /// Excel 的「盈亏」（win/loss）：正数向上、负数向下的等高分柱
    WinLoss,
}

impl SparkKind {
    pub fn label(self) -> &'static str {
        match self {
            SparkKind::Line => "折线",
            SparkKind::Column => "柱形",
            SparkKind::WinLoss => "盈亏",
        }
    }
}

/// 空单元格怎么处理（对应 `displayEmptyCellsAs`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum EmptyAs {
    /// 断开（gap）
    #[default]
    Gap,
    /// 当 0（zero）
    Zero,
    /// 用直线连起来（span）
    Connect,
}

impl EmptyAs {
    pub fn key(self) -> &'static str {
        match self {
            EmptyAs::Gap => "gap",
            EmptyAs::Zero => "zero",
            EmptyAs::Connect => "span",
        }
    }
    pub fn from_key(s: &str) -> Self {
        match s {
            "zero" => EmptyAs::Zero,
            "span" => EmptyAs::Connect,
            _ => EmptyAs::Gap,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            EmptyAs::Gap => "空单元格显示为空白",
            EmptyAs::Zero => "空单元格显示为零",
            EmptyAs::Connect => "用直线连接数据点",
        }
    }
}

/// 一条迷你图
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Sparkline {
    /// 锚点格（0-based）
    pub r: u32,
    pub c: u32,
    /// 数据所在工作表名；None = 和锚点同一张表，空名称表示来源表已删除。
    pub source_sheet: Option<String>,
    /// 数据区（0-based，含端点）
    pub rect: (u32, u32, u32, u32),
    pub kind: SparkKind,
    /// 主色（colorSeries）
    pub color: [u8; 3],
    /// 标记所有数据点（折线才有意义）
    pub markers: bool,
    pub high: bool,
    pub low: bool,
    pub first: bool,
    pub last: bool,
    /// 负值用 colorNegative 画（折线/柱形）
    pub negative: bool,
    /// 显示水平坐标轴（零线）
    pub axis: bool,
    pub empty: EmptyAs,
}

impl Default for Sparkline {
    fn default() -> Self {
        Self {
            r: 0,
            c: 0,
            source_sheet: None,
            rect: (0, 0, 0, 0),
            kind: SparkKind::Line,
            // Excel 默认主色 #376092（Office 主题蓝）
            color: [0x37, 0x60, 0x92],
            markers: false,
            high: false,
            low: false,
            first: false,
            last: false,
            negative: false,
            axis: false,
            empty: EmptyAs::Gap,
        }
    }
}

impl Sparkline {
    /// `'表名'!$A$1:$E$1` 形式的数据引用（写文件用）
    pub fn data_ref(&self, own_sheet: &str) -> String {
        if self.source_sheet.as_deref() == Some("") { return "#REF!".into(); }
        let name = self.source_sheet.as_deref().unwrap_or(own_sheet);
        format!(
            "'{}'!${}${}:${}${}",
            name.replace('\'', "''"),
            crate::model::col_label(self.rect.1),
            self.rect.0 + 1,
            crate::model::col_label(self.rect.3),
            self.rect.2 + 1
        )
    }

    /// 数据点个数（列数或行数里大的那个）
    pub fn point_count(&self) -> usize {
        let rows = (self.rect.2 - self.rect.0 + 1) as usize;
        let cols = (self.rect.3 - self.rect.1 + 1) as usize;
        rows.max(cols)
    }

    /// 显示用摘要：`折线  A1:E1`
    pub fn title(&self, own_sheet: &str) -> String {
        format!("{}  {}", self.kind.label(), self.data_ref(own_sheet))
    }

    fn same_style(&self, o: &Sparkline) -> bool {
        self.kind == o.kind
            && self.color == o.color
            && self.markers == o.markers
            && self.high == o.high
            && self.low == o.low
            && self.first == o.first
            && self.last == o.last
            && self.negative == o.negative
            && self.axis == o.axis
            && self.empty == o.empty
    }
}

/// 解析数据引用：`'S1'!$A$1:$E$1` / `Sheet1!A1:E1` / `A1:E1`
/// 返回 (表名, 区域)。表名带引号时按 Excel 规则还原 `''` → `'`。
pub fn parse_ref(s: &str) -> Option<(Option<String>, (u32, u32, u32, u32))> {
    let s = s.trim();
    let (sheet, range) = match s.rfind('!') {
        Some(i) => {
            let mut name = s[..i].trim().to_string();
            if name.starts_with('\'') && name.ends_with('\'') && name.len() >= 2 {
                name = name[1..name.len() - 1].replace("''", "'");
            }
            (Some(name), s[i + 1..].trim())
        }
        None => (None, s),
    };
    let range = crate::arr::parse_a1_range(range)?;
    Some((sheet, range))
}

const SPARKLINE_URI: &str = "{05C60535-1F16-4fd2-B633-F4F36F0B64E0}";
const XM_NS: &str = "http://schemas.microsoft.com/office/excel/2006/main";

/// 只读原生扩展的直接 x14:sparklineGroups。游标保留 worksheet 和 extLst 的别名绑定。
pub fn parse_sheet(xml: &str) -> Vec<Sparkline> {
    let mut out = Vec::new();
    if xml.contains("sparklineGroups") {
        let read = crate::patch::visit_x14_extension(xml, SPARKLINE_URI, "sparklineGroups", |reader| {
            read_groups(reader, &mut out)
        });
        if read.is_err() {
            return Vec::new();
        }
    }
    out
}

fn read_groups(reader: quick_xml::NsReader<&[u8]>, out: &mut Vec<Sparkline>) -> anyhow::Result<()> {
    read_group_slots(reader, out, |_, _| {})
}

fn read_group_slots(
    mut reader: quick_xml::NsReader<&[u8]>,
    out: &mut Vec<Sparkline>,
    mut record: impl FnMut(std::ops::Range<usize>, std::ops::Range<usize>),
) -> anyhow::Result<()> {
    let base_at = reader.buffer_position();
    let mut active = (0usize, 0usize);
    use crate::patch::X14_NS;
    use quick_xml::{events::Event, name::ResolveResult};

    // depth 0–3 依次是组列表、单组、组内图列表和单图。其它子树原样跳过。
    let mut depth = 0usize;
    let mut base = Sparkline::default();
    let mut source = None;
    let mut anchor = None;
    loop {
        let before = (reader.buffer_position() - base_at) as usize;
        let (ns, event) = reader.read_resolved_event()?;
        let uri = match ns {
            ResolveResult::Bound(ns) => ns.0,
            _ => "",
        };
        let paired = matches!(event, Event::Start(_));
        match event {
            Event::Start(tag) | Event::Empty(tag) => {
                let name = tag.local_name();
                let attr = |key: &str| tag.try_get_attribute(key).ok().flatten()
                    .map(|a| crate::model::xml_unescape(a.value.as_ref()));
                let flag = |key| matches!(attr(key).as_deref(), Some("1" | "true"));
                match (depth, uri, name.as_ref()) {
                    (0, X14_NS, "sparklineGroup") if paired => {
                        active = (before, out.len());
                        let kind = match attr("type").as_deref() {
                            Some("column") => SparkKind::Column,
                            Some("stacked") => SparkKind::WinLoss,
                            _ => SparkKind::Line,
                        };
                        base = Sparkline {
                            kind,
                            color: [0x37, 0x60, 0x92],
                            markers: flag("markers"),
                            high: flag("high"),
                            low: flag("low"),
                            first: flag("first"),
                            last: flag("last"),
                            negative: flag("negative") || kind == SparkKind::WinLoss,
                            axis: flag("displayXAxis"),
                            empty: EmptyAs::from_key(&attr("displayEmptyCellsAs").unwrap_or_default()),
                            ..Default::default()
                        };
                        depth += 1;
                    }
                    (1, X14_NS, "colorSeries") => {
                        if let Some(color) = attr("rgb").as_deref().and_then(parse_argb) {
                            base.color = color;
                        }
                        if paired { reader.read_to_end(tag.name())?; }
                    }
                    (1, X14_NS, "sparklines") if paired => depth += 1,
                    (2, X14_NS, "sparkline") if paired => {
                        source = None;
                        anchor = None;
                        depth += 1;
                    }
                    (3, XM_NS, "f" | "sqref") if paired => {
                        let value = crate::xml_scope::simple_text(|| reader.read_event())?;
                        if name.as_ref() == "f" {
                            source = if value == "#REF!" {
                                Some((Some(String::new()), (0, 0, 0, 0)))
                            } else {
                                parse_ref(&value)
                            };
                        } else {
                            anchor = crate::arr::parse_a1_range(&value);
                        }
                    }
                    _ if paired => { reader.read_to_end(tag.name())?; }
                    _ => {}
                }
            }
            Event::End(_) if depth == 0 => return Ok(()),
            Event::End(_) => {
                if depth == 1 {
                    record(
                        active.0..(reader.buffer_position() - base_at) as usize,
                        active.1..out.len(),
                    );
                }
                if depth == 3 && let (Some((source_sheet, rect)), Some((r, c, _, _))) = (source.take(), anchor.take()) {
                    out.push(Sparkline { r, c, source_sheet, rect, ..base.clone() });
                }
                depth -= 1;
            }
            Event::Eof => anyhow::bail!("迷你图分组未闭合"),
            _ => {}
        }
    }
}

/// 把一组迷你图写成 `<ext …>` 块（不含 `<extLst>` 外壳）。
/// 相邻且格式相同的合成一个组，和 Excel 的分组语义一致。
pub fn groups_xml(list: &[Sparkline], own_sheet: &str) -> String {
    if list.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(
        "<ext uri=\"{05C60535-1F16-4fd2-B633-F4F36F0B64E0}\" \
         xmlns:x14=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/main\">\
         <x14:sparklineGroups xmlns:xm=\"http://schemas.microsoft.com/office/excel/2006/main\">",
    );
    write_groups(&mut out, list, own_sheet, false);
    out.push_str("</x14:sparklineGroups></ext>");
    out
}

fn write_groups(out: &mut String, list: &[Sparkline], own_sheet: &str, declare: bool) {
    let mut groups: Vec<Vec<&Sparkline>> = Vec::new();
    for sp in list {
        match groups.last_mut() {
            Some(g) if g[0].same_style(sp) => g.push(sp),
            _ => groups.push(vec![sp]),
        }
    }
    for g in groups {
        let s = g[0];
        out.push_str("<x14:sparklineGroup");
        if declare {
            out.push_str(&format!(
                r#" xmlns:x14="{}" xmlns:xm="{XM_NS}""#,
                crate::patch::X14_NS
            ));
        }
        match s.kind {
            SparkKind::Line => {}
            SparkKind::Column => out.push_str(" type=\"column\""),
            SparkKind::WinLoss => out.push_str(" type=\"stacked\""),
        }
        out.push_str(&format!(
            " displayEmptyCellsAs=\"{}\"",
            s.empty.key()
        ));
        for (name, on) in [
            ("markers", s.markers),
            ("high", s.high),
            ("low", s.low),
            ("first", s.first),
            ("last", s.last),
            ("negative", s.negative),
            ("displayXAxis", s.axis),
        ] {
            if on {
                out.push_str(&format!(" {name}=\"1\""));
            }
        }
        out.push('>');
        let argb = |c: [u8; 3]| format!("FF{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
        out.push_str(&format!("<x14:colorSeries rgb=\"{}\"/>", argb(s.color)));
        out.push_str("<x14:colorNegative rgb=\"FFD00000\"/>");
        out.push_str("<x14:colorAxis rgb=\"FF000000\"/>");
        out.push_str("<x14:colorMarkers rgb=\"FFD00000\"/>");
        out.push_str("<x14:colorFirst rgb=\"FFD00000\"/>");
        out.push_str("<x14:colorLast rgb=\"FFD00000\"/>");
        out.push_str("<x14:colorHigh rgb=\"FFD00000\"/>");
        out.push_str("<x14:colorLow rgb=\"FFD00000\"/>");
        out.push_str("<x14:sparklines>");
        for sp in &g {
            out.push_str(&format!(
                "<x14:sparkline><xm:f>{}</xm:f><xm:sqref>{}</xm:sqref></x14:sparkline>",
                crate::xml_text::text(&sp.data_ref(own_sheet)),
                crate::model::cell_name(sp.r, sp.c)
            ));
        }
        out.push_str("</x14:sparklines></x14:sparklineGroup>");
    }
}

/// 把迷你图写回工作表 XML：仅操作根 `<worksheet>` 直接子 `<extLst>`，支持 `<x:worksheet>` 等命名空间前缀，
/// 绝不误匹配 `<cfRule><extLst>` 等嵌套扩展块。
pub fn set_sparklines(xml: &str, list: &[Sparkline], own_sheet: &str) -> String {
    try_set_sparklines(xml, list, own_sheet).unwrap_or_else(|_| xml.to_owned())
}

// Generate *new* group slots with self-contained bindings. Existing groups
// keep their own spelling and may inherit arbitrary x14/xm aliases.
fn inserted_groups(list: &[Sparkline], own: &str) -> String {
    let mut xml = String::new();
    write_groups(&mut xml, list, own, true);
    xml
}

fn update_group_slots(xml: &str, list: &[Sparkline], own: &str) -> anyhow::Result<Option<String>> {
    let mut old = Vec::new();
    let mut groups = Vec::new();
    crate::patch::visit_x14_slots(xml, SPARKLINE_URI, "sparklineGroups", |reader, base| {
        read_group_slots(reader, &mut old, |r, items| {
            groups.push((base + r.start..base + r.end, items))
        })
    })?;
    if groups.is_empty() {
        return Ok(None);
    }
    let mut by_anchor = std::collections::HashMap::with_capacity(list.len());
    for sp in list {
        anyhow::ensure!(
            by_anchor.insert((sp.r, sp.c), sp).is_none(),
            "迷你图目标格重复"
        );
    }
    let mut seen = std::collections::HashSet::with_capacity(old.len());
    let mut edits = Vec::new();
    let mut tail = 0;
    for (span, items) in groups {
        tail = span.end;
        if items.is_empty() {
            continue;
        }
        let existing = &old[items];
        let mut matching = true;
        let mut selected = Vec::new();
        for prior in existing {
            anyhow::ensure!(
                seen.insert((prior.r, prior.c)),
                "原表有多个迷你图占用同一格"
            );
            if let Some(live) = by_anchor.remove(&(prior.r, prior.c)) {
                matching &= prior.rect == live.rect
                    && prior.same_style(live)
                    && prior.source_sheet.as_deref().unwrap_or(own)
                        == live.source_sheet.as_deref().unwrap_or(own);
                selected.push(live);
            } else {
                matching = false;
            }
        }
        if !matching {
            let generated: Vec<_> = selected.into_iter().cloned().collect();
            edits.push((span, inserted_groups(&generated, own)));
        }
    }
    let mut fresh = Vec::with_capacity(by_anchor.len());
    for sp in list {
        if by_anchor.contains_key(&(sp.r, sp.c)) {
            fresh.push(sp.clone());
        }
    }
    if !fresh.is_empty() {
        edits.push((tail..tail, inserted_groups(&fresh, own)));
    }
    Ok(Some(crate::xml_scope::edited_fragment(
        xml,
        0..xml.len(),
        edits,
    )?))
}

fn try_set_sparklines(xml: &str, list: &[Sparkline], own_sheet: &str) -> anyhow::Result<String> {
    if !list.is_empty()
        && xml.contains("sparklineGroups")
        && let Some(updated) = update_group_slots(xml, list, own_sheet)?
    {
        return Ok(updated);
    }
    let block = groups_xml(list, own_sheet);
    crate::patch::try_upsert_root_ext(
        xml,
        |ext| ext.uri.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(SPARKLINE_URI)),
        "sparklineGroups",
        (!block.is_empty()).then_some(block.as_str()),
    )
}

fn parse_argb(s: &str) -> Option<[u8; 3]> {
    let t = s.trim();
    let hex = if t.len() == 8 { &t[2..] } else { t };
    if hex.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}


/// 保存收尾：把迷你图写回各表（只处理 dirty 的表）
pub fn apply(path: &Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb.sheets.iter().any(|s| s.sparklines_dirty) {
        return Ok(());
    }
    let targets = crate::patch::sheet_targets(path)?;
    let mut map: std::collections::HashMap<String, (Vec<Sparkline>, String)> =
        std::collections::HashMap::new();
    for s in &wb.sheets {
        if !s.sparklines_dirty {
            continue;
        }
        let part = targets.get(&s.name)
            .ok_or_else(|| anyhow::anyhow!("找不到工作表「{}」的迷你图部件", s.name))?;
        map.insert(part.clone(), (s.sparklines.clone(), s.name.clone()));
    }
    if map.is_empty() {
        return Ok(());
    }
    crate::patch::rewrite_zip_borrowed(path, |name| map.contains_key(name), |name, bytes| {
        let (list, sheet_name) = &map[name];
        crate::patch::transform_worksheet(name, bytes, true, |shell| {
            try_set_sparklines(shell, list, sheet_name)
        })
    })
}

/// Row-major source values for both grid and print. Large ranges are sampled
/// over their full extent. Keep the extrema and both ends of every bucket,
/// including gaps at bucket boundaries. Iterate populated cells only.
pub fn values_from_sheet(sheet: &crate::Sheet, rect: (u32, u32, u32, u32)) -> Vec<Option<f64>> {
    const BUDGET: usize = 4096;
    let (r1, c1, r2, c2) = rect;
    if r2 < r1 || c2 < c1 || r2 >= 1_048_576 || c2 >= 16_384 {
        return Vec::new();
    }
    let num = |v: &crate::Value| match v {
        crate::Value::Number(n) if n.is_finite() => Some(*n),
        crate::Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    };
    let width = (c2 - c1 + 1) as usize;
    let len = width * (r2 - r1 + 1) as usize;
    if len <= BUDGET {
        return (0..len).map(|i| {
            let cell = sheet.get_view(r1 + (i / width) as u32, c1 + (i % width) as u32)?;
            num(&cell.value())
        }).collect();
    }
    // Reserve one slot for the trailing gap. Each bucket needs up to four
    // samples, one preceding gap and three internal gaps.
    let stride = len.div_ceil((BUDGET - 1) / 8);
    let mut buckets = vec![[None::<(usize, f64)>; 4]; len.div_ceil(stride)];
    for (key, cell) in sheet.iter_rect_views(rect) {
        let Some(v) = num(&cell.value()) else { continue };
        let i = (key.row - r1) as usize * width + (key.col - c1) as usize;
        let b = &mut buckets[i / stride];
        for (slot, replace) in [
            b[0].is_none_or(|(idx, _)| i < idx),
            b[1].is_none_or(|(idx, x)| v < x || (v == x && i < idx)),
            b[2].is_none_or(|(idx, x)| v > x || (v == x && i > idx)),
            b[3].is_none_or(|(idx, _)| i > idx),
        ].into_iter().enumerate() {
            if replace { b[slot] = Some((i, v)); }
        }
    }
    let mut out = Vec::with_capacity(BUDGET);
    let mut next = 0;
    for mut b in buckets {
        b.sort_unstable_by_key(|entry| entry.map(|(idx, _)| idx));
        if b[3].is_none() {
            out.push(None);
            next += stride;
            continue;
        }
        for (idx, v) in b.into_iter().flatten() {
            if idx < next { continue; }
            if (next..idx).any(|i| sheet.get_view(r1 + (i / width) as u32, c1 + (i % width) as u32)
                .and_then(|cell| num(&cell.value())).is_none()) {
                out.push(None);
            }
            out.push(Some(v));
            next = idx + 1;
        }
    }
    if next < len { out.push(None); }
    out
}

pub fn values(wb: &crate::Workbook, sheet_idx: usize, sp: &Sparkline) -> Vec<Option<f64>> {
    let source = match &sp.source_sheet {
        Some(name) => wb.sheets.iter().find(|s| !name.is_empty() && s.name.eq_ignore_ascii_case(name)),
        None => wb.sheets.get(sheet_idx),
    };
    source.map(|sheet| values_from_sheet(sheet, sp.rect)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本机 Excel 365 造出来的真实片段（三种类型 + 一个双迷你图组）
    const EXCEL: &str = r#"<worksheet><sheetData/><extLst><ext uri="{05C60535-1F16-4fd2-B633-F4F36F0B64E0}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:sparklineGroups xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><x14:sparklineGroup displayEmptyCellsAs="gap" xr2:uid="{556C111C}"><x14:colorSeries rgb="FF376092"/><x14:colorNegative rgb="FFD00000"/><x14:sparklines><x14:sparkline><xm:f>'S1'!A1:E1</xm:f><xm:sqref>G1</xm:sqref></x14:sparkline><x14:sparkline><xm:f>'S1'!A2:E2</xm:f><xm:sqref>G2</xm:sqref></x14:sparkline></x14:sparklines></x14:sparklineGroup><x14:sparklineGroup type="stacked" displayEmptyCellsAs="gap" negative="1"><x14:colorSeries rgb="FFFF0000"/><x14:sparklines><x14:sparkline><xm:f>'S1'!A3:E3</xm:f><xm:sqref>F3</xm:sqref></x14:sparkline></x14:sparklines></x14:sparklineGroup><x14:sparklineGroup type="column" displayEmptyCellsAs="zero" high="1" low="1"><x14:colorSeries rgb="FF00B050"/><x14:sparklines><x14:sparkline><xm:f>'S1'!A2:E2</xm:f><xm:sqref>F2</xm:sqref></x14:sparkline></x14:sparklines></x14:sparklineGroup></x14:sparklineGroups></ext></extLst></worksheet>"#;

    #[test]
    fn parses_excel_groups() {
        let list = parse_sheet(EXCEL);
        assert_eq!(list.len(), 4, "四条迷你图");
        assert_eq!((list[0].r, list[0].c), (0, 6));
        assert_eq!(list[0].kind, SparkKind::Line);
        assert_eq!(list[0].color, [0x37, 0x60, 0x92]);
        assert_eq!(list[0].rect, (0, 0, 0, 4));
        assert_eq!(list[0].source_sheet.as_deref(), Some("S1"));
        // 第二条同组，共享格式
        assert_eq!(list[1].color, list[0].color);
        // 盈亏
        assert_eq!(list[2].kind, SparkKind::WinLoss);
        assert!(list[2].negative);
        assert_eq!(list[2].color, [0xFF, 0x00, 0x00]);
        // 柱形 + 高低点 + 空单元当零
        assert_eq!(list[3].kind, SparkKind::Column);
        assert!(list[3].high && list[3].low);
        assert_eq!(list[3].empty, EmptyAs::Zero);
        assert_eq!(list[3].color, [0x00, 0xB0, 0x50]);
    }

    #[test]
    fn roundtrip_replaces_old_ext() {
        let mut list = parse_sheet(EXCEL);
        list[0].color = [1, 2, 3];
        let xml = set_sparklines(EXCEL, &list, "S1");
        let again = parse_sheet(&xml);
        assert_eq!(again.len(), 4);
        assert_eq!(again[0].color, [1, 2, 3]);
        // 模型是拍平的：改一条不会连带改同组的另一条（写回时按格式重新分组）
        assert_eq!(again[1].color, [0x37, 0x60, 0x92], "G2 保持原色");
        // 只剩一个 extLst、一个 ext
        assert_eq!(xml.matches("<extLst>").count(), 1);
        assert_eq!(xml.matches("{05C60535-1F16-4fd2-B633-F4F36F0B64E0}").count(), 1);
        // 依旧排在 worksheet 末尾
        assert!(xml.trim_end().ends_with("</worksheet>"));
    }

    #[test]
    fn clearing_removes_ext_lst() {
        let xml = set_sparklines(EXCEL, &[], "S1");
        assert!(!xml.contains("extLst"), "空列表要把 extLst 清干净：{xml}");
    }

    #[test]
    fn keeps_other_extensions() {
        let src = r#"<worksheet><extLst><ext uri="{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:dataValidations/></ext></extLst></worksheet>"#;
        let sp = Sparkline {
            r: 2,
            c: 3,
            rect: (0, 0, 0, 4),
            ..Default::default()
        };
        let xml = set_sparklines(src, &[sp], "S1");
        assert!(xml.contains("dataValidations"), "别的扩展不能丢");
        assert!(xml.contains("<x14:sparklineGroup"));
        assert_eq!(xml.matches("<extLst>").count(), 1);
    }

    #[test]
    fn parse_ref_handles_quotes() {
        assert_eq!(
            parse_ref("'My Sheet'!$A$1:$E$1"),
            Some((Some("My Sheet".into()), (0, 0, 0, 4)))
        );
        assert_eq!(
            parse_ref("'It''s'!A1:A3"),
            Some((Some("It's".into()), (0, 0, 2, 0)))
        );
        assert_eq!(parse_ref("B2:D4"), Some((None, (1, 1, 3, 3))));
        assert_eq!(parse_ref("坏的"), None);
    }

    #[test]
    fn data_ref_quotes_sheet() {
        let mut sp = Sparkline {
            c: 5,
            rect: (0, 0, 0, 4),
            source_sheet: Some("一季度 数据".into()),
            ..Default::default()
        };
        assert_eq!(sp.data_ref("S1"), "'一季度 数据'!$A$1:$E$1");
        sp.source_sheet = None;
        assert_eq!(sp.data_ref("S 1"), "'S 1'!$A$1:$E$1");
    }

    const SS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

    #[test]
    fn mixed_extension_prefixes_save_and_reopen() {
        use crate::{fixups, model::{Value, Workbook}, patch, xlsx};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.xlsx");
        let part = "xl/worksheets/sheet1.xml";
        xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let xml = format!(concat!(
            "<x:worksheet xmlns:x='{0}' xmlns='{0}'>",
            "<x:sheetData><x:row r='1'><x:c r='A1'><x:v>17</x:v></x:c>",
            "<x:c r='B1'><x:v>23</x:v></x:c></x:row></x:sheetData>",
            "<extLst /></x:worksheet>"
        ), SS);
        patch::append_entry(&path, part, xml.as_bytes()).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(23.0));
        wb.sheets[0].sparklines.push(Sparkline {
            c: 2, rect: (0, 0, 0, 1), kind: SparkKind::Column, markers: true, ..Default::default()
        });
        wb.sheets[0].sparklines_dirty = true;
        xlsx::save_atomic(&path, &wb).unwrap();

        let read = || String::from_utf8(fixups::read_part_file(&path, part).unwrap()).unwrap();
        let result = read();
        let parsed = roxmltree::Document::parse(&result).expect("根与 extLst 不同词法前缀仍须正确配对");
        let lists: Vec<_> = parsed.root_element().children().filter(|n| n.has_tag_name((SS, "extLst"))).collect();
        assert_eq!(lists.len(), 1, "{result}");
        assert_eq!(crate::xml_scope::tag_qname(&result[lists[0].range()]), "extLst");
        let ext = lists[0].children().find(|n| n.has_tag_name((SS, "ext"))).unwrap();
        assert_eq!(ext.attribute("uri"), Some(SPARKLINE_URI));
        assert!(ext.children().any(|n| n.has_tag_name((patch::X14_NS, "sparklineGroups"))));
        let (mut again, diag) = xlsx::load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert_eq!(again.sheets[0].sparklines.len(), 1);
        let sp = &again.sheets[0].sparklines[0];
        assert_eq!((sp.r, sp.c, sp.rect, sp.kind), (0, 2, (0, 0, 0, 1), SparkKind::Column));
        assert!(sp.markers);
        again.sheets[0].sparklines.clear();
        again.sheets[0].sparklines_dirty = true;
        xlsx::save_atomic(&path, &again).unwrap();
        assert!(!read().contains("extLst"));
        let saved = xlsx::load(&path).unwrap();
        assert_eq!(saved.sheets[0].value(0, 0), Value::Number(17.0));
        assert_eq!(saved.sheets[0].value(0, 1), Value::Number(23.0));
        assert!(saved.sheets[0].sparklines.is_empty());
    }

    #[test]
    fn extension_scope_preserves_aliases_unknown_nodes_and_grid() {
        let sp = Sparkline { r: 2, c: 5, rect: (2, 0, 2, 4), ..Default::default() };
        let other = groups_xml(&[Sparkline { r: 17, ..Default::default() }], "Other")
            .replace(SPARKLINE_URI, "other");
        let foreign = format!("<v:ext uri='{SPARKLINE_URI}'><v:sparklineGroups/></v:ext>");
        let keep = format!("<!-- keep --><v:record/><![CDATA[<ext/>]]>{foreign}{other}");
        let grid = (1..=2100).map(|row| format!("<s:row r='{row}'><s:c r='A{row}'><s:v>8</s:v></s:c></s:row>"))
            .collect::<String>();
        let hidden = format!("<v:extLst><v:ext uri='{SPARKLINE_URI}'/></v:extLst>");
        let start = format!("\u{feff}<s:worksheet xmlns:s='{SS}' xmlns='{SS}' xmlns:v='urn:foreign'><s:sheetData>");
        let end = format!("</s:sheetData>{hidden}<a:extLst xmlns:a='{SS}' xmlns:s='urn:foreign'>{keep}</a:extLst></s:worksheet>");
        let original = format!("{start}{grid}{end}");
        assert!(parse_sheet(&original).is_empty());
        let result = crate::patch::transform_worksheet("sheet.xml", original.as_bytes(), true, |shell| {
            assert_eq!(shell, format!("{start}{end}"));
            try_set_sparklines(shell, std::slice::from_ref(&sp), "S")
        }).unwrap().unwrap();
        let saved = String::from_utf8(result).unwrap();
        assert!(saved.contains(&grid) && saved.contains(&keep) && saved.contains(&hidden));
        assert!(saved.contains("<a:ext uri=\"{05C60535"));
        let parsed = roxmltree::Document::parse(&saved).unwrap();
        assert_eq!(parsed.root_element().children().filter(|n| n.has_tag_name((SS, "extLst"))).count(), 1);
        let read = parse_sheet(&saved);
        assert_eq!(read.len(), 1);
        assert_eq!((read[0].r, read[0].c, read[0].rect), (2, 5, sp.rect));
        assert_eq!(try_set_sparklines(&saved, &[], "S").unwrap(), original);

        // x14、xm 的词法别名和继承声明不影响解析。
        let aliased = groups_xml(std::slice::from_ref(&sp), "S")
            .replace("x14:", "data:").replace("xm:", "ref:")
            .replace("xmlns:x14", "xmlns:data").replace("xmlns:xm", "xmlns:ref");
        let aliased = format!("<worksheet xmlns='{SS}'><extLst>{aliased}</extLst></worksheet>");
        assert_eq!(parse_sheet(&aliased)[0].rect, sp.rect);

        // 父容器也可能合法使用 x14 作为 SpreadsheetML 的别名。
        let conflict = format!("<s:worksheet xmlns:s='{SS}'><x14:extLst xmlns:x14='{SS}'/></s:worksheet>");
        let next = try_set_sparklines(&conflict, &[sp], "S").unwrap();
        let parsed = roxmltree::Document::parse(&next).unwrap();
        assert!(parsed.descendants().any(|n| n.has_tag_name((SS, "ext"))));
        assert_eq!(parse_sheet(&next).len(), 1);
    }

    #[test]
    fn ambiguous_extension_writes_keep_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ambiguous.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        wb.sheets[0].sparklines.push(Sparkline { c: 3, ..Default::default() });
        wb.sheets[0].sparklines_dirty = true;
        for body in [
            "<extLst/><a:extLst/>".to_owned(),
            format!("<extLst><ext uri='{SPARKLINE_URI}'><v:unknown/></ext></extLst>"),
        ] {
            let xml = format!("<worksheet xmlns='{SS}' xmlns:a='{SS}' xmlns:v='urn:other'><sheetData/>{body}</worksheet>");
            crate::patch::append_entry(&path, "xl/worksheets/sheet1.xml", xml.as_bytes()).unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(apply(&path, &wb).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(set_sparklines(&xml, &wb.sheets[0].sparklines, &wb.sheets[0].name), xml);
        }
    }

    #[test]
    fn h7_set_sparklines_handles_prefixed_worksheet_and_never_touches_cfrule_extlst() {
        let sp = Sparkline {
            r: 0,
            c: 5,
            rect: (0, 0, 0, 3),
            ..Default::default()
        };
        // 1) Worksheet with NO root <extLst>, only a nested <cfRule><extLst>.
        let ws_cf = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><sheetData/><conditionalFormatting sqref="A1:A5"><cfRule type="dataBar" priority="1"><dataBar><cfvo type="min"/><cfvo type="max"/><color rgb="FF638EC6"/></dataBar><extLst><ext uri="{B025F937-C7B1-47D3-B67F-A62EFF666E3E}"><x14:id>{11111111-2222-3333-4444-555555555555}</x14:id></ext></extLst></cfRule></conditionalFormatting></worksheet>"#;
        let with_sp = set_sparklines(ws_cf, &[sp.clone()], "Sheet1");
        let doc = roxmltree::Document::parse(&with_sp).expect("well-formed worksheet XML");
        let root_children: Vec<&str> = doc
            .root_element()
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name())
            .collect();
        assert_eq!(root_children, vec!["sheetData", "conditionalFormatting", "extLst"]);
        // Nested <cfRule><extLst> must NOT contain sparklineGroups.
        let cf_node = doc
            .root_element()
            .children()
            .find(|n| n.has_tag_name("conditionalFormatting"))
            .unwrap();
        assert!(!cf_node.descendants().any(|n| n.tag_name().name() == "sparklineGroups"));
        assert!(cf_node.descendants().any(|n| n.tag_name().name() == "id"));
        // Clearing sparklines must leave <cfRule><extLst> untouched and drop only root <extLst>.
        let cleared = set_sparklines(&with_sp, &[], "Sheet1");
        assert!(cleared.contains("{11111111-2222-3333-4444-555555555555}"));
        let doc_cleared = roxmltree::Document::parse(&cleared).unwrap();
        let cleared_children: Vec<&str> = doc_cleared
            .root_element()
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name())
            .collect();
        assert_eq!(cleared_children, vec!["sheetData", "conditionalFormatting"]);

        // 2) Prefixed <x:worksheet> with existing <x:extLst>.
        let ws_pfx = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetData/><x:extLst><x:ext uri="{OTHER-EXT}"/></x:extLst></x:worksheet>"#;
        let pfx_out = set_sparklines(ws_pfx, &[sp], "Sheet1");
        let pfx_doc = roxmltree::Document::parse(&pfx_out).expect("prefixed worksheet sparklines must parse");
        assert!(pfx_out.contains("<x:ext uri=\"{05C60535-1F16-4fd2-B633-F4F36F0B64E0}\""));
        assert!(pfx_doc.descendants().any(|n| n.tag_name().name() == "sparklineGroups"));
        let pfx_cleared = set_sparklines(&pfx_out, &[], "Sheet1");
        assert!(pfx_cleared.contains("{OTHER-EXT}") && !pfx_cleared.contains("sparklineGroups"));
    }

    #[test]
    fn h3_sparkline_esc_strips_xml_illegal_control_chars() {
        let sp = Sparkline {
            r: 0,
            c: 5,
            rect: (0, 0, 0, 3),
            ..Default::default()
        };
        let ws = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;
        let out = set_sparklines(ws, &[sp], "表\x00\x0B\x0C\u{FFFE}1");
        roxmltree::Document::parse(&out).expect("sparklines XML must be valid XML 1.0");
        assert!(!out.contains('\x00') && !out.contains('\x0B') && !out.contains('\x0C'));
        assert!(!out.contains('\u{FFFE}'));
        assert!(out.contains("表1"));
    }
}
