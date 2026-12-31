//! Pure native streaming OOXML package writer for both brand-new workbooks
//! and existing-package rebuilds (zero external DOM serializer dependency).
use crate::xml_scope::UnqualifiedAttrs;
use crate::model::{Cell, CellRef, Sheet, Value, Workbook};
use anyhow::{Context, Result, ensure};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    hash::{BuildHasherDefault, Hasher},
    io::{BufWriter, Read, Write},
    ops::Range,
    path::Path,
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

#[derive(Default)]
pub(super) struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        const K: u64 = 0x517cc1b727220a95;
        let mut h = self.0;
        while bytes.len() >= 8 {
            let v = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            h = (h.rotate_left(5) ^ v).wrapping_mul(K);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let v = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as u64;
            h = (h.rotate_left(5) ^ v).wrapping_mul(K);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            h = (h.rotate_left(5) ^ (b as u64)).wrapping_mul(K);
        }
        self.0 = h;
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517cc1b727220a95);
    }
}

pub(super) type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
type FxHashSet<K> = HashSet<K, BuildHasherDefault<FxHasher>>;

/// Every valid in-memory worksheet is supported by the native streaming writer.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn supported(sheet: &Sheet) -> bool {
    let _ = sheet;
    true
}

/// Preserve unpaired surrogates as native ST_Xstring escapes. Normal text,
/// including literal strings such as "_xD83D_", is escaped separately.
pub(super) fn encode_cell_text_xml(text: &crate::model::CellText) -> Cow<'_, str> {
    let Some(units) = text.unpaired_units() else { return crate::xml_text::xstring_text(text); };
    use std::fmt::Write as _;
    let mut xml = String::new();
    let mut valid = String::new();
    for unit in char::decode_utf16(units.iter().copied()) {
        match unit {
            Ok(c) => valid.push(c),
            Err(err) => {
                xml.push_str(&crate::xml_text::xstring_text(&valid));
                valid.clear();
                write!(xml, "_x{:04X}_", err.unpaired_surrogate()).unwrap();
            }
        }
    }
    xml.push_str(&crate::xml_text::xstring_text(&valid));
    Cow::Owned(xml)
}

/// Decode OOXML `ST_Xstring` `_xHHHH_` escapes (matching `xlsx_load::office_text`).
pub(crate) fn decode_xstring(s: &str) -> Cow<'_, str> {
    if !s.contains("_x") {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    let unit = |s: &str| {
        s.as_bytes()
            .get(..7)
            .filter(|b| b.starts_with(b"_x") && b[6] == b'_')
            .and_then(|b| std::str::from_utf8(&b[2..6]).ok())
            .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|s| u16::from_str_radix(s, 16).ok())
    };
    while let Some(pos) = rest.find("_x") {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if let Some(u) = unit(rest) {
            rest = &rest[7..];
            let mut value = u32::from(u);
            if (0xd800..=0xdbff).contains(&u) {
                if let Some(low @ 0xdc00..=0xdfff) = unit(rest) {
                    value = 0x10000 + (value - 0xd800) * 1024 + u32::from(low) - 0xdc00;
                    rest = &rest[7..];
                }
            }
            out.push(char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER));
        } else {
            out.push('_');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn encode_formula_xml(raw: &str, formula_names: &crate::FormulaNames, source_formula: Option<&str>) -> String {
    let raw = raw.strip_prefix('=').unwrap_or(raw);
    let formula = match source_formula {
        // Retain legacy unqualified reducers on a cache-only save. A new or
        // edited expression uses the current workbook's actual name bindings.
        Some(source) if crate::formula_from_ooxml(source) == raw
            && crate::qualify_formula(source, formula_names, false) == source => Cow::Borrowed(source),
        _ => crate::add_fn_prefixes_with_names_cow(raw, formula_names),
    };
    crate::xml_text::text_keep_quotes(&formula)
}

pub(super) fn encode_rich_inline(
    runs: &[crate::richtext::RichRun],
    prefix: &str,
    cell: &Cell,
) -> String {
    let sources = match &cell.value {
        Value::Text(text) => text.run_sources(),
        _ => &[],
    };
    use std::fmt::Write as _;
    let mut out = format!("<{prefix}is>");
    let mut sources = sources.iter().peekable();
    for (index, run) in runs.iter().enumerate() {
        let source = sources
            .next_if(|s| s.index == index)
            .filter(|s| s.text == run.text);
        let _ = write!(out, "<{prefix}r>");
        let has_pr = source.is_some()
            || run.bold
            || run.italic
            || run.underline
            || run.strikethrough
            || matches!(run.vert_align, 1 | 2)
            || run.color.is_some()
            || run.size.is_some_and(|v| v.is_finite() && v > 0.0)
            || run.font.as_ref().is_some_and(|f| !f.is_empty());
        if has_pr {
            let _ = write!(out, "<{prefix}rPr>");
            if run.bold {
                let _ = write!(out, "<{prefix}b/>");
            } else if source.is_some_and(|s| s.bold_off) {
                let _ = write!(out, r#"<{prefix}b val="0"/>"#);
            }
            if run.italic {
                let _ = write!(out, "<{prefix}i/>");
            }
            if run.strikethrough {
                let _ = write!(out, "<{prefix}strike/>");
            }
            if run.underline {
                let _ = write!(out, "<{prefix}u/>");
            }
            match run.vert_align {
                1 => {
                    let _ = write!(out, "<{prefix}vertAlign val=\"superscript\"/>");
                }
                2 => {
                    let _ = write!(out, "<{prefix}vertAlign val=\"subscript\"/>");
                }
                _ => {}
            }
            if let Some(s) = source.filter(|s| s.resolved.get() == Some(&run.color)) {
                let _ = write!(out, "<{prefix}color");
                if let Some(theme) = s.theme {
                    let _ = write!(out, r#" theme="{theme}""#);
                } else if let Some(index) = s.indexed {
                    let _ = write!(out, r#" indexed="{index}""#);
                }
                if s.tint != 0.0 {
                    let _ = write!(out, r#" tint="{}""#, s.tint);
                }
                out.push_str("/>");
            } else if let Some([r, g, b]) = run.color {
                let _ = write!(out, "<{prefix}color rgb=\"FF{r:02X}{g:02X}{b:02X}\"/>");
            }
            if let Some(sz) = run.size.filter(|v| v.is_finite() && *v > 0.0) {
                let _ = write!(out, "<{prefix}sz val=\"{sz}\"/>");
            }
            if let Some(f) = run.font.as_deref().filter(|f| !f.is_empty()) {
                let _ = write!(out, "<{prefix}rFont val=\"{}\"/>", crate::xml_text::attr(f));
            }
            let _ = write!(out, "</{prefix}rPr>");
        }
        let _ = write!(
            out,
            "<{prefix}t xml:space=\"preserve\">{}</{prefix}t></{prefix}r>",
            crate::xml_text::xstring_text(&run.text)
        );
    }
    let _ = write!(out, "</{prefix}is>");
    out
}

fn valid_arrays_map(sheet: &Sheet) -> HashMap<CellRef, (u32, u32, u32, u32)> {
    let mut map = HashMap::with_capacity(sheet.arrays.len());
    for &(anchor, rect) in &sheet.arrays {
        if (rect.0, rect.1) == (anchor.row, anchor.col)
            && rect.2 >= rect.0
            && rect.3 >= rect.1
            && rect.2 < crate::sync::MAX_ROWS
            && rect.3 < crate::sync::MAX_COLS
            && sheet.get(anchor.row, anchor.col).is_some_and(|c| c.formula.is_some())
        {
            map.entry(anchor).or_insert(rect);
        }
    }
    map
}

fn build_merge_cells_xml(merges: &[(u32, u32, u32, u32)], prefix: &str) -> String {
    use std::fmt::Write as _;
    let mut seen = HashSet::with_capacity(merges.len());
    let mut valid = Vec::with_capacity(merges.len());
    for &(r1, c1, r2, c2) in merges {
        if r1 <= r2
            && c1 <= c2
            && r2 < crate::sync::MAX_ROWS
            && c2 < crate::sync::MAX_COLS
            && seen.insert((r1, c1, r2, c2))
        {
            valid.push((r1, c1, r2, c2));
        }
    }
    if valid.is_empty() {
        return String::new();
    }
    let mut out = format!("<{prefix}mergeCells count=\"{}\">", valid.len());
    for (r1, c1, r2, c2) in valid {
        let _ = write!(
            out,
            "<{prefix}mergeCell ref=\"{}:{}\"/>",
            crate::model::cell_name(r1, c1),
            crate::model::cell_name(r2, c2)
        );
    }
    let _ = write!(out, "</{prefix}mergeCells>");
    out
}

pub(super) fn patch_auto_filter(
    root_open_tag: &str,
    footer: &str,
    af_xml: &str,
    prefix: &str,
) -> String {
    let wrapped = format!("{root_open_tag}{footer}");
    let Ok(doc) = roxmltree::Document::parse(&wrapped) else {
        return footer.to_owned();
    };
    let offset = root_open_tag.len();
    let root = doc.root_element();
    let mut remove_ranges: Vec<Range<usize>> = Vec::new();
    for ch in root.children().filter(|n| n.is_element()) {
        if ch.tag_name().name() == "autoFilter" {
            let r = ch.range();
            remove_ranges.push((r.start - offset)..(r.end - offset));
        }
    }
    let mut out = footer.to_owned();
    for r in remove_ranges.into_iter().rev() {
        out.replace_range(r, "");
    }
    if af_xml.is_empty() {
        return out;
    }
    let mut block = af_xml.to_owned();
    if !prefix.is_empty() && block.starts_with("<autoFilter") && !block.contains("xmlns=") {
        block.insert_str(
            "<autoFilter".len(),
            " xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"",
        );
    }
    let wrapped2 = format!("{root_open_tag}{out}");
    let Ok(doc2) = roxmltree::Document::parse(&wrapped2) else {
        return out;
    };
    let root2 = doc2.root_element();
    let insert_at = root2
        .children()
        .filter(|n| n.is_element())
        .find(|n| {
            !matches!(
                n.tag_name().name(),
                "sheetCalcPr" | "sheetProtection" | "protectedRanges" | "scenarios"
            )
        })
        .map(|n| n.range().start - offset)
        .or_else(|| out.rfind("</"))
        .unwrap_or(out.len());
    out.insert_str(insert_at, &block);
    out
}

pub(super) fn patch_merge_cells(
    root_open_tag: &str,
    footer: &str,
    merges: &[(u32, u32, u32, u32)],
    prefix: &str,
) -> String {
    let wrapped = format!("{root_open_tag}{footer}");
    let Ok(doc) = roxmltree::Document::parse(&wrapped) else {
        return footer.to_owned();
    };
    let offset = root_open_tag.len();
    let root = doc.root_element();
    let mut remove_ranges: Vec<Range<usize>> = Vec::new();
    for ch in root.children().filter(|n| n.is_element()) {
        if ch.tag_name().name() == "mergeCells" {
            let r = ch.range();
            remove_ranges.push((r.start - offset)..(r.end - offset));
        }
    }
    let mut out = footer.to_owned();
    for r in remove_ranges.into_iter().rev() {
        out.replace_range(r, "");
    }
    let block = build_merge_cells_xml(merges, prefix);
    if block.is_empty() {
        return out;
    }
    let wrapped2 = format!("{root_open_tag}{out}");
    let Ok(doc2) = roxmltree::Document::parse(&wrapped2) else {
        return out;
    };
    let root2 = doc2.root_element();
    let insert_at = root2
        .children()
        .filter(|n| n.is_element())
        .find(|n| {
            !matches!(
                n.tag_name().name(),
                "sheetCalcPr"
                    | "sheetProtection"
                    | "protectedRanges"
                    | "scenarios"
                    | "autoFilter"
                    | "sortState"
                    | "dataConsolidate"
                    | "customSheetViews"
            )
        })
        .map(|n| n.range().start - offset)
        .or_else(|| out.rfind("</"))
        .unwrap_or(out.len());
    out.insert_str(insert_at, &block);
    out
}

pub(super) fn update_dimension_in_header(
    header: &str,
    root_qname: &str,
    bounds: Option<(u32, u32, u32, u32)>,
) -> String {
    let closed = format!("{header}</{root_qname}>");
    let Ok(doc) = roxmltree::Document::parse(&closed) else {
        return header.to_owned();
    };
    let root = doc.root_element();
    let Some(dim_attr) = crate::xml_scope::child(root, "dimension")
        .and_then(|n| n.unqualified_attr_node("ref"))
    else {
        return header.to_owned();
    };
    let reference = match bounds {
        Some((top, left, bottom, right)) => {
            let first = crate::model::cell_name(top, left);
            let end = crate::model::cell_name(bottom, right);
            if first == end {
                first
            } else {
                format!("{first}:{end}")
            }
        }
        None => "A1".to_owned(),
    };
    let mut out = header.to_owned();
    out.replace_range(dim_attr.range_value(), &reference);
    out
}

// New tabs have no source XML. Emit both defaults even on the fast path
// where an empty list of custom spans says nothing about the grid size.
pub(super) fn write_initial_grid(sheet: &Sheet, out: &mut dyn Write) -> std::io::Result<()> {
    let (format, columns) = sheet_format_pr_and_init_cols(sheet, false);
    out.write_all(format.as_bytes())?;
    out.write_all(columns.as_bytes())
}

fn sheet_format_pr_and_init_cols(sheet: &Sheet, include_outline_levels: bool) -> (String, String) {
    use std::fmt::Write as _;
    let mut fmt_pr = String::from("<sheetFormatPr");
    let default_height = crate::patch::layout_xml::projected_rows(&sheet.rows).0;
    if default_height <= 0.0 {
        fmt_pr.push_str(" defaultRowHeight=\"15\" zeroHeight=\"1\"");
    } else if (default_height - crate::layout::STANDARD_ROW_H).abs() > 0.01
        || (default_height - sheet.rows.default_size()).abs() > 0.01
    {
        let _ = write!(
            fmt_pr,
            " defaultRowHeight=\"{:.2}\" customHeight=\"1\"",
            default_height * 72.0 / 96.0
        );
    } else {
        fmt_pr.push_str(" defaultRowHeight=\"15\"");
    }
    if include_outline_levels {
        if let Some(max_rlv) = sheet.row_levels.values().copied().max().filter(|&v| v > 0) {
            let _ = write!(fmt_pr, " outlineLevelRow=\"{max_rlv}\"");
        }
        if let Some(max_clv) = sheet.col_levels.values().copied().max().filter(|&v| v > 0) {
            let _ = write!(fmt_pr, " outlineLevelCol=\"{max_clv}\"");
        }
    }
    fmt_pr.push_str("/>");

    let has_col_default = (sheet.cols.default_size() - crate::layout::DEFAULT_COL_W).abs() > 0.01;
    let init_cols = if has_col_default {
        let w = ((sheet.cols.default_size() - 5.0) / 8.0).max(0.0);
        format!("<cols><col min=\"1\" max=\"16384\" width=\"{w:.2}\" customWidth=\"1\"/></cols>")
    } else {
        String::new()
    };
    (fmt_pr, init_cols)
}

fn minimal_sheet_shell_xml(sheet: &Sheet, tab_selected: bool) -> String {
    let sel = if tab_selected { " tabSelected=\"1\"" } else { "" };
    let merges = build_merge_cells_xml(&sheet.merges, "");
    let (fmt_pr, init_cols) = sheet_format_pr_and_init_cols(sheet, false);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
<sheetPr><outlinePr summaryBelow=\"1\" summaryRight=\"1\" showOutlineSymbols=\"1\"/><pageSetUpPr fitToPage=\"0\"/></sheetPr>\
<dimension ref=\"A1\"/>\
<sheetViews><sheetView{sel} workbookViewId=\"0\"/></sheetViews>\
{fmt_pr}{init_cols}\
<sheetData/>{merges}\
<printOptions gridLines=\"0\" headings=\"0\" horizontalCentered=\"0\" verticalCentered=\"0\"/>\
<pageMargins left=\"0.7\" right=\"0.7\" top=\"0.75\" bottom=\"0.75\" header=\"0.3\" footer=\"0.3\"/>\
<pageSetup paperSize=\"9\" orientation=\"portrait\" scale=\"100\"/>\
</worksheet>"
    )
}

fn direct_sheet_shell_xml(sheet: &Sheet, tab_selected: bool, formula_names: &crate::FormulaNames) -> Result<String> {
    let sel = if tab_selected { " tabSelected=\"1\"" } else { "" };
    let merges = build_merge_cells_xml(&sheet.merges, "");
    let (fmt_pr, init_cols) = sheet_format_pr_and_init_cols(sheet, true);

    let mut shell = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
<sheetPr><outlinePr summaryBelow=\"1\" summaryRight=\"1\" showOutlineSymbols=\"1\"/><pageSetUpPr fitToPage=\"0\"/></sheetPr>\
<dimension ref=\"A1\"/>\
<sheetViews><sheetView{sel} workbookViewId=\"0\"/></sheetViews>\
{fmt_pr}{init_cols}\
<sheetData/>{merges}\
<printOptions gridLines=\"0\" headings=\"0\" horizontalCentered=\"0\" verticalCentered=\"0\"/>\
<pageMargins left=\"0.7\" right=\"0.7\" top=\"0.75\" bottom=\"0.75\" header=\"0.3\" footer=\"0.3\"/>\
<pageSetup paperSize=\"9\" orientation=\"portrait\" scale=\"100\"/>\
</worksheet>"
    );

    if sheet.tab_color.is_some() {
        shell = crate::patch::set_tab_color(&shell, sheet.tab_color);
    }
    if !sheet.outline_summary_below || !sheet.outline_summary_right || !sheet.outline_symbols {
        shell = crate::patch::set_outline_pr(
            &shell,
            sheet.outline_summary_below,
            sheet.outline_summary_right,
            sheet.outline_symbols,
        );
    }
    if sheet.zoom_scale != 100 || !sheet.show_gridlines || !sheet.show_headings {
        shell = crate::patch::set_sheet_view_xml(
            &shell,
            sheet.zoom_scale,
            sheet.show_gridlines,
            sheet.show_headings,
        );
    }
    if sheet.freeze.is_some() {
        shell = crate::patch::fresh_freeze_xml(&shell, sheet);
    }
    if !sheet.cols.spans().is_empty()
        || !sheet.hidden_cols.is_empty()
        || !sheet.col_levels.is_empty()
    {
        let mut col_changes: BTreeMap<u32, crate::patch::layout_xml::Change> = BTreeMap::new();
        for (&c, &w) in sheet.cols.entries() {
            if c < crate::sync::MAX_COLS {
                col_changes.entry(c).or_default().size = Some(Some(w));
            }
        }
        for &c in sheet.hidden_cols.iter() {
            if c < crate::sync::MAX_COLS {
                col_changes.entry(c).or_default().hidden = Some(true);
            }
        }
        for (&c, &lv) in &sheet.col_levels {
            if c < crate::sync::MAX_COLS && lv > 0 {
                col_changes.entry(c).or_default().level = Some(lv);
            }
        }
        if !col_changes.is_empty() {
            if let Some(sd_pos) = shell.find("<sheetData") {
                let updated_head =
                    crate::patch::layout_xml::apply_header(&shell[..sd_pos], &col_changes)?;
                let mut next = String::with_capacity(updated_head.len() + shell.len() - sd_pos);
                next.push_str(&updated_head);
                next.push_str(&shell[sd_pos..]);
                shell = next;
            }
        }
    }
    if sheet.protection.is_some() || !sheet.protected_ranges.is_empty() {
        shell = crate::patch::set_sheet_protection_and_ranges(
            &shell,
            sheet.protection.as_ref(),
            (!sheet.protected_ranges.is_empty()).then_some(sheet.protected_ranges.as_slice()),
        );
    }
    if let Some(f) = super::worksheet_filter(sheet)
        && !f.has_any_color_filter()
    {
        shell = crate::patch::insert_auto_filter(&shell, &crate::patch::auto_filter_xml(f));
    }
    if !sheet.cf.blocks.is_empty() && sheet.cf.dxfs.is_empty() {
        shell = crate::patch::try_insert_cf(
            &shell,
            &crate::patch::cf_blocks_xml_with_tables(&sheet.cf.blocks, formula_names),
        )?;
    }
    if !sheet.dv.is_empty() {
        shell = crate::patch::try_insert_dv(
            &shell,
            &crate::patch::dv_xml_with_tables(&sheet.dv, formula_names),
        )?;
    }
    if sheet.page != crate::page::PageSetup::default() {
        shell = crate::patch::try_set_page_setup(&shell, &sheet.page)?;
    }
    if !sheet.ignored_errors.is_empty() {
        let mut cells: Vec<(u32, u32)> = sheet.ignored_errors.iter().copied().collect();
        cells.sort_unstable();
        shell = crate::patch::edit_ignored_errors(&shell, &cells)?;
    }
    Ok(shell)
}

pub(super) fn minimal_styles_xml() -> &'static str {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<fonts count=\"1\"><font><sz val=\"11\"/><color rgb=\"FF000000\"/><name val=\"Calibri\"/></font></fonts>\
<fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills>\
<borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders>\
<cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>\
<cellXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/></cellXfs>\
<cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles>\
<dxfs count=\"0\"/>\
<tableStyles count=\"0\" defaultTableStyle=\"TableStyleMedium2\" defaultPivotStyle=\"PivotStyleLight16\"/>\
</styleSheet>"
}

fn build_fresh_package_xmls(
    wb: &Workbook,
    sheet_names: &[&str],
    has_sst: bool,
    has_metadata: bool,
    has_audit: bool,
    full_calc_on_load: bool,
    include_direct_workbook_meta: bool,
) -> Result<(String, String, String, String)> {
    use std::fmt::Write as _;
    let mut ct = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\
<Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>",
    );
    let mut wb_rels = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
    );
    let date_attr = if wb.date_system.is_1904() {
        " date1904=\"1\""
    } else {
        ""
    };
    let sharing_xml = wb.file_sharing.as_ref().map(|s| s.to_xml()).unwrap_or_default();
    let wb_prot_xml = if include_direct_workbook_meta {
        wb.protection.as_ref().map(|p| p.to_xml()).unwrap_or_default()
    } else {
        String::new()
    };
    let active_tab = wb.effective_active_sheet();
    let active_tab_attr = if active_tab > 0 {
        format!(" activeTab=\"{active_tab}\"")
    } else {
        String::new()
    };
    let mut wb_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
{sharing_xml}<workbookPr{date_attr}/>{wb_prot_xml}\
<bookViews><workbookView xWindow=\"0\" yWindow=\"0\" windowWidth=\"24000\" windowHeight=\"12000\"{active_tab_attr}/></bookViews>\
<sheets>"
    );
    let any_visible_sheet = wb.sheets.iter().any(|s| !s.is_hidden());
    for (idx, name) in sheet_names.iter().enumerate() {
        let n = idx + 1;
        let _ = write!(
            ct,
            "<Override PartName=\"/xl/worksheets/sheet{n}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"
        );
        let _ = write!(
            wb_rels,
            "<Relationship Id=\"rId{n}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{n}.xml\"/>"
        );
        let state_attr = if include_direct_workbook_meta && any_visible_sheet {
            match wb.sheets.get(idx).map(|s| s.visibility()) {
                Some(crate::model::SheetVisibility::VeryHidden) => " state=\"veryHidden\"",
                Some(crate::model::SheetVisibility::Hidden) => " state=\"hidden\"",
                _ => "",
            }
        } else {
            ""
        };
        let _ = write!(
            wb_xml,
            "<sheet name=\"{}\" sheetId=\"{n}\"{state_attr} r:id=\"rId{n}\"/>",
            crate::xml_text::attr(name)
        );
    }
    let mut next_rid = sheet_names.len() + 1;
    let _ = write!(
        wb_rels,
        "<Relationship Id=\"rId{next_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>"
    );
    next_rid += 1;
    if has_sst {
        let _ = write!(
            ct,
            "<Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"{SST_CONTENT_TYPE}\"/>"
        );
        let _ = write!(
            wb_rels,
            "<Relationship Id=\"rId{next_rid}\" Type=\"{SST_REL}\" Target=\"sharedStrings.xml\"/>"
        );
        next_rid += 1;
    }
    if has_metadata {
        let _ = write!(
            ct,
            "<Override PartName=\"/xl/metadata.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml\"/>"
        );
        let _ = write!(
            wb_rels,
            "<Relationship Id=\"rId{next_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sheetMetadata\" Target=\"metadata.xml\"/>"
        );
        next_rid += 1;
    }
    if has_audit {
        ct.push_str(
            "<Override PartName=\"/customXml/cellanAudit.xml\" ContentType=\"application/xml\"/>\
<Override PartName=\"/customXml/cellanAuditProps.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.customXmlProperties+xml\"/>\
<Override PartName=\"/docProps/custom.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.custom-properties+xml\"/>",
        );
        let _ = write!(
            wb_rels,
            "<Relationship Id=\"rId{next_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXml\" Target=\"../customXml/cellanAudit.xml\"/>"
        );
    }
    ct.push_str("</Types>");
    wb_rels.push_str("</Relationships>");
    wb_xml.push_str("</sheets>");

    if include_direct_workbook_meta {
        let formula_names = crate::collect_formula_names(wb);
        let mut defs = String::new();
        for (name, local, text) in &wb.names {
            if name == crate::patch::MANUAL_HIDDEN_NAME {
                continue;
            }
            crate::patch::append_user_name_xml(
                &mut defs, "", name, *local, text, wb.is_name_hidden(name, *local), &formula_names,
            )?;
        }
        let manual_hidden: BTreeMap<String, Vec<(u32, u32)>> = crate::patch::manual_hidden_payload(wb);
        if !manual_hidden.is_empty() {
            let encoded = crate::patch::encode_manual_hidden_intervals(&manual_hidden)?;
            let _ = write!(
                defs,
                "<definedName name=\"{}\" hidden=\"1\">{encoded}</definedName>",
                crate::patch::MANUAL_HIDDEN_NAME
            );
        }
        if !defs.is_empty() {
            wb_xml.push_str("<definedNames>");
            wb_xml.push_str(&defs);
            wb_xml.push_str("</definedNames>");
        }
    }

    wb_xml.push_str(if full_calc_on_load {
        "<calcPr calcId=\"0\" fullCalcOnLoad=\"1\""
    } else {
        "<calcPr calcId=\"191029\""
    });
    if wb.precision_as_displayed {
        wb_xml.push_str(" fullPrecision=\"0\"");
    }
    wb_xml.push_str("/>");
    wb_xml.push_str("</workbook>");
    crate::patch::set_compatibility_version(&mut wb_xml, wb.compatibility_version)?;

    if include_direct_workbook_meta {
        for (idx, sheet) in wb.sheets.iter().enumerate() {
            if sheet.page.print_area.is_some()
                || sheet.page.title_rows.is_some()
                || sheet.page.title_cols.is_some()
            {
                wb_xml = crate::patch::set_print_names(
                    &wb_xml,
                    idx as u32,
                    &sheet.name,
                    &sheet.page,
                );
            }
        }
        if wb.calc_manual {
            wb_xml = crate::patch::set_calc_mode(&wb_xml, true);
        }
        if wb.calc_iterate
            || wb.calc_max_iterations != 100
            || (wb.calc_max_change - 0.001).abs() > 1e-12
        {
            wb_xml = crate::patch::set_calc_iteration(
                &wb_xml,
                wb.calc_iterate,
                wb.calc_max_iterations,
                wb.calc_max_change,
            );
        }
    }

    let root_rels = if has_audit {
        String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/custom-properties\" Target=\"docProps/custom.xml\"/>\
</Relationships>",
        )
    } else {
        String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
</Relationships>",
        )
    };
    Ok((ct, root_rels, wb_xml, wb_rels))
}

/// Write a tiny (~1.5 KB) valid OOXML skeleton so all post-save metadata patches
/// (CF, DV, layout, notes, tables, drawings, charts, pivots, etc.) run on an empty
/// grid before `fresh::write` streams the cell data + styles + SST in one pass.
pub(super) fn write_fresh_skeleton(path: &Path, wb: &Workbook) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let fallback_sheet = Sheet::new_blank("Sheet1");
    let sheets: Vec<&Sheet> = if wb.sheets.is_empty() {
        vec![&fallback_sheet]
    } else {
        wb.sheets.iter().collect()
    };
    let names: Vec<&str> = sheets.iter().map(|s| s.name.as_str()).collect();
    let (ct, root_rels, wb_xml, wb_rels) =
        build_fresh_package_xmls(wb, &names, false, false, false, false, false)?;

    let file = File::create(path).with_context(|| format!("创建文件失败 {}", path.display()))?;
    let mut out = ZipWriter::new(BufWriter::with_capacity(64 * 1024, file));
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1));
    out.start_file("[Content_Types].xml", opts)?;
    out.write_all(ct.as_bytes())?;
    out.start_file("_rels/.rels", opts)?;
    out.write_all(root_rels.as_bytes())?;
    out.start_file("xl/workbook.xml", opts)?;
    out.write_all(wb_xml.as_bytes())?;
    out.start_file("xl/_rels/workbook.xml.rels", opts)?;
    out.write_all(wb_rels.as_bytes())?;
    out.start_file(STYLES_PART, opts)?;
    out.write_all(minimal_styles_xml().as_bytes())?;
    let active_tab = wb.effective_active_sheet();
    for (idx, sheet) in sheets.iter().enumerate() {
        let part = format!("xl/worksheets/sheet{}.xml", idx + 1);
        out.start_file(part, opts)?;
        out.write_all(minimal_sheet_shell_xml(sheet, idx == active_tab).as_bytes())?;
    }
    out.finish()?.flush()?;
    Ok(())
}

/// True when a brand-new workbook needs zero multi-part post-save patches (charts,
/// pictures, textboxes, tables, notes, hyperlinks, sparklines, scenarios, DXFs, pivots)
/// and can be streamed directly to `path` in a single parallel ZIP pass!
pub(super) fn can_write_direct(wb: &Workbook, wants_macro: bool) -> bool {
    if wants_macro
        || wb.sheets.is_empty()
        || !wb.sheets.iter().any(|s| !s.hidden)
        || !wb.sources.is_empty()
        || !wb.links.is_empty()
        || !wb.pivots.is_empty()
        || wb.external_pivots.iter().any(|p| p.rect != p.original_rect)
        || !wb.pivots_removed_parts.is_empty()
        || !wb.pivot_calc_fields.is_empty()
        || !wb.pivot_shifts.is_empty()
        || std::env::var("SC_FAIL_SAVE_STEP").is_ok()
    {
        return false;
    }
    wb.sheets.iter().all(|s| {
        s.cf.dxfs.is_empty()
            && s.filter.as_ref().is_none_or(|f| !f.has_any_color_filter())
            && s.notes.is_empty()
            && s.threads.is_empty()
            && !s.scenario_settings.has_source()
            && s.scenarios.is_empty()
            && s.sparklines.is_empty()
            && s.hyperlinks.is_empty()
            && s.textboxes.is_empty()
            && !s.foreign_anchors_dirty
            && s.pictures.is_empty()
            && s.charts.is_empty()
            && s.tables.is_empty()
    })
}

use crate::package_rels::SST_PART;
const STYLES_PART: &str = "xl/styles.xml";

/// Paired OPC declarations for the *first* styles table. Work on the text already
/// staged for this save so concurrent SST, metadata and custom-property additions survive.
pub(super) fn declare_styles(xml: &str, part: &str) -> Result<Option<String>> {
    use crate::package_rels::{self as rels, Rel};
    const TRANS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/";
    const STRICT: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships/";
    if part == super::dynamic::TYPES {
        return crate::fixups::append_content_types(
            xml,
            None,
            [(
                STYLES_PART,
                "application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml",
            )],
        );
    }
    ensure!(part == rels::WORKBOOK, "样式只能登记到工作簿关系部件");
    let links = rels::parse(xml)?;
    let owner = rels::sole_internal(
        part,
        &links,
        |kind| {
            [TRANS, STRICT]
                .iter()
                .any(|p| kind.strip_prefix(*p) == Some("styles"))
        },
        "样式表",
    )?;
    if let Some((_, dest)) = owner {
        ensure!(
            dest == STYLES_PART,
            "已有样式表关系指向 {dest}，无法将新样式写入默认位置"
        );
        return Ok(None);
    }
    ensure!(
        !links
            .iter()
            .any(|r| r.part(part).as_deref() == Some(STYLES_PART)),
        "默认样式路径已有其他关系使用"
    );
    let prefix = if links.iter().any(|link| link.kind.starts_with(STRICT)) {
        STRICT
    } else {
        TRANS
    };
    let id = rels::next_id(links.iter().map(|link| link.id.as_str()));
    rels::append(
        xml,
        &[Rel::new(id, format!("{prefix}styles"), "styles.xml")],
    )
    .map(Some)
}
const SST_REL: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings";
const SST_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml";

pub(super) struct FreshResult {
    pub(super) styles: Option<super::delta::SavedStyles>,
    pub(super) trusted_parts: HashMap<String, (u32, u64)>,
    pub(super) handled_layout_sheets: HashSet<u64>,
    pub(super) handled_filter_sheets: HashSet<u64>,
    pub(super) handled_freeze_sheets: HashSet<u64>,
    pub(super) handled_cf_sheets: HashSet<u64>,
    pub(super) handled_dv_sheets: HashSet<u64>,
    pub(super) handled_audit: bool,
    pub(super) rebuilt_non_canonical_xfs: HashMap<u64, std::sync::Arc<crate::store::CellStyles>>,
    pub(super) updated_clean_shells: HashMap<u64, ((u32, u64), std::sync::Arc<str>)>,
    pub(super) cell_xfs_preserved: bool,
}

pub(super) struct OrigXfContext<'a> {
    pub(super) base_styles: &'a crate::store::CellStyles,
    pub(super) non_canonical_xfs: &'a crate::store::CellStyles,
    pub(super) canonical_xf: &'a [Option<u16>],
    pub(super) style_unchanged: &'a [bool],
    pub(super) style_edits: &'a crate::model::CellJournal,
    pub(super) xf_overrides: Option<&'a HashMap<CellRef, Option<u16>>>,
}

/// Standard zlib GF(2) CRC-32 combination (`crc32(A || B)` from `crc32(A)`, `crc32(B)`, `B.len()`).
pub(super) fn crc32_combine(mut crc1: u32, crc2: u32, mut len2: u64) -> u32 {
    if len2 == 0 {
        return crc1;
    }
    #[inline]
    fn gf2_matrix_times(mat: &[u32; 32], mut vec: u32) -> u32 {
        let mut sum = 0u32;
        let mut i = 0usize;
        while vec != 0 {
            if (vec & 1) != 0 {
                sum ^= mat[i];
            }
            vec >>= 1;
            i += 1;
        }
        sum
    }
    #[inline]
    fn gf2_matrix_square(square: &mut [u32; 32], mat: &[u32; 32]) {
        for n in 0..32 {
            square[n] = gf2_matrix_times(mat, mat[n]);
        }
    }
    let mut odd = [0u32; 32];
    let mut even = [0u32; 32];
    odd[0] = 0xedb8_8320;
    let mut row = 1u32;
    for n in 1..32 {
        odd[n] = row;
        row <<= 1;
    }
    gf2_matrix_square(&mut even, &odd);
    gf2_matrix_square(&mut odd, &even);
    loop {
        gf2_matrix_square(&mut even, &odd);
        if (len2 & 1) != 0 {
            crc1 = gf2_matrix_times(&even, crc1);
        }
        len2 >>= 1;
        if len2 == 0 {
            break;
        }
        gf2_matrix_square(&mut odd, &even);
        if (len2 & 1) != 0 {
            crc1 = gf2_matrix_times(&odd, crc1);
        }
        len2 >>= 1;
        if len2 == 0 {
            break;
        }
    }
    crc1 ^ crc2
}

/// Compress a raw RFC 1951 deflate chunk (no zlib header) and compute its CRC-32.
/// Non-final chunks end with `FlushCompress::Sync` (byte-aligned); the last chunk ends with `FlushCompress::Finish`.
pub(super) fn deflate_raw_chunk(data: &[u8], level: u32, is_last: bool) -> Result<(Vec<u8>, u32)> {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    let mut block = RawDeflateBlock::new(level, (data.len() / 4).max(1024));
    block.append(data)?;
    Ok((block.finish(is_last)?, crc.sum()))
}

/// One independent RFC 1951 block group. Only the final group may set BFINAL.
/// Sync flush explicitly emits a byte-aligned empty stored block before the
/// next independently encoded group starts with an empty dictionary.
struct RawDeflateBlock {
    state: flate2::Compress,
    output: Vec<u8>,
}

impl RawDeflateBlock {
    fn new(level: u32, capacity: usize) -> Self {
        Self {
            state: flate2::Compress::new(flate2::Compression::new(level), false),
            output: Vec::with_capacity(capacity),
        }
    }

    fn append(&mut self, mut input: &[u8]) -> std::io::Result<()> {
        while !input.is_empty() {
            if self.output.len() == self.output.capacity() {
                self.output.reserve(input.len().clamp(16 * 1024, 512 * 1024));
            }
            let before_in = self.state.total_in();
            let before_out = self.output.len();
            self.state.compress_vec(input, &mut self.output, flate2::FlushCompress::None)?;
            let consumed = (self.state.total_in() - before_in) as usize;
            if consumed == 0 && self.output.len() == before_out {
                return Err(std::io::Error::other("deflate made no progress"));
            }
            input = &input[consumed..];
        }
        Ok(())
    }

    fn finish(mut self, last: bool) -> std::io::Result<Vec<u8>> {
        let flush = if last { flate2::FlushCompress::Finish } else { flate2::FlushCompress::Sync };
        loop {
            self.output.reserve(64 * 1024);
            let before_out = self.output.len();
            let status = self.state.compress_vec(&[], &mut self.output, flush)?;
            if (last && status == flate2::Status::StreamEnd)
                || (!last && status == flate2::Status::Ok && self.output.len() < self.output.capacity())
            {
                return Ok(self.output);
            }
            if before_out == self.output.len() {
                return Err(std::io::Error::other("incomplete deflate flush"));
            }
        }
    }
}

/// Pre-compressed RFC 1951 deflate chunks ready for zero-copy splicing into a `ZipWriter`
/// without allocating or copying a contiguous intermediate single-entry ZIP buffer.
pub(super) struct PrecompressedEntry {
    pub(super) crc: u32,
    pub(super) uncompressed_size: u64,
    pub(super) chunks: Vec<Vec<u8>>,
}

impl PrecompressedEntry {
    pub(super) fn write_to<W: Write + std::io::Seek>(
        &self,
        out: &mut ZipWriter<W>,
        name: &str,
    ) -> Result<()> {
        write_precompressed_chunks_to(
            out,
            name,
            self.crc,
            self.uncompressed_size,
            &self.chunks,
        )
    }

    #[cfg(test)]
    pub(super) fn to_single_entry_zip(&self, name: &str) -> Result<Vec<u8>> {
        build_single_entry_zip(name, self.crc, self.uncompressed_size, &self.chunks)
    }
}

/// Zero-copy virtual single-entry ZIP reader over `(local header, compressed chunks, central dir)`.
/// Allows `ZipWriter::raw_copy_file` to stream compressed chunks straight from worker buffers into
/// the output `BufWriter` without allocating a contiguous 10–100 MB intermediate ZIP buffer.
struct ChunkedSingleZipReader<'a> {
    header: Vec<u8>,
    chunks: &'a [Vec<u8>],
    directory: Vec<u8>,
    ends: Vec<u64>,
    pos: u64,
}

impl<'a> ChunkedSingleZipReader<'a> {
    fn new(header: Vec<u8>, chunks: &'a [Vec<u8>], directory: Vec<u8>) -> Self {
        let mut ends = Vec::with_capacity(chunks.len() + 2);
        let mut acc = header.len() as u64;
        ends.push(acc);
        for c in chunks {
            acc += c.len() as u64;
            ends.push(acc);
        }
        acc += directory.len() as u64;
        ends.push(acc);
        Self {
            header,
            chunks,
            directory,
            ends,
            pos: 0,
        }
    }

    #[inline]
    fn total_len(&self) -> u64 {
        *self.ends.last().unwrap_or(&0)
    }
}

impl Read for ChunkedSingleZipReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let total = self.total_len();
        if buf.is_empty() || self.pos >= total {
            return Ok(0);
        }
        let seg = self.ends.partition_point(|&e| e <= self.pos);
        if seg >= self.ends.len() {
            return Ok(0);
        }
        let seg_start = if seg == 0 { 0 } else { self.ends[seg - 1] };
        let slice: &[u8] = if seg == 0 {
            &self.header
        } else if seg <= self.chunks.len() {
            &self.chunks[seg - 1]
        } else {
            &self.directory
        };
        let off = (self.pos - seg_start) as usize;
        let avail = &slice[off..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for ChunkedSingleZipReader<'_> {
    fn seek(&mut self, style: std::io::SeekFrom) -> std::io::Result<u64> {
        let total = self.total_len() as i128;
        let target: i128 = match style {
            std::io::SeekFrom::Start(n) => i128::from(n),
            std::io::SeekFrom::End(d) => total + i128::from(d),
            std::io::SeekFrom::Current(d) => i128::from(self.pos) + i128::from(d),
        };
        if target < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid seek to a negative position",
            ));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

/// Splice pre-compressed RFC 1951 deflate chunks directly into `out` via `raw_copy_file`
/// without allocating a contiguous intermediate ZIP buffer.
pub(super) fn write_precompressed_chunks_to<W: Write + std::io::Seek>(
    out: &mut ZipWriter<W>,
    name: &str,
    crc32: u32,
    uncompressed_size: u64,
    compressed_chunks: &[Vec<u8>],
) -> Result<()> {
    let comp_total = compressed_chunks.iter().map(|c| c.len() as u64).sum();
    let (header, directory) = deflate_zip_envelope(name, crc32, uncompressed_size, comp_total)?;
    let reader = ChunkedSingleZipReader::new(header, compressed_chunks, directory);
    let mut mini_zip = ZipArchive::new(reader)?;
    out.raw_copy_file(mini_zip.by_index_raw(0)?)?;
    Ok(())
}

/// Build an in-memory standard single-entry ZIP wrapping pre-compressed RFC 1951 deflate chunks
/// so tests can inspect the raw ZIP envelope directly.
#[cfg(test)]
pub(super) fn build_single_entry_zip(
    name: &str,
    crc32: u32,
    uncompressed_size: u64,
    compressed_chunks: &[Vec<u8>],
) -> Result<Vec<u8>> {
    let comp_total = compressed_chunks.iter().map(|c| c.len() as u64).sum();
    let (mut header, directory) = deflate_zip_envelope(name, crc32, uncompressed_size, comp_total)?;
    header.reserve(comp_total as usize + directory.len());
    for chunk in compressed_chunks {
        header.extend_from_slice(chunk);
    }
    header.extend_from_slice(&directory);
    Ok(header)
}

fn deflate_zip_envelope(name: &str, crc32: u32, uncompressed_size: u64, comp_total: u64) -> Result<(Vec<u8>, Vec<u8>)> {
    let uncomp_u32 = u32::try_from(uncompressed_size).context("ZIP 条目未压缩大小超过 4GB")?;
    let comp_u32 = u32::try_from(comp_total).context("ZIP 条目压缩大小超过 4GB")?;
    let name_bytes = name.as_bytes();
    let name_len = u16::try_from(name_bytes.len()).context("ZIP 条目名过长")?;
    let flags: u16 = if name.is_ascii() { 0 } else { 1 << 11 };
    let cd_offset = u32::try_from(30 + name_bytes.len() as u64 + comp_total)
        .context("ZIP 中央目录偏移超过 4GB")?;
    let cd_size = (46 + name_bytes.len()) as u32;

    let mut buf = Vec::with_capacity(30 + name_bytes.len());
    buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&flags.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0x0021u16.to_le_bytes());
    buf.extend_from_slice(&crc32.to_le_bytes());
    buf.extend_from_slice(&comp_u32.to_le_bytes());
    buf.extend_from_slice(&uncomp_u32.to_le_bytes());
    buf.extend_from_slice(&name_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(name_bytes);
    let header = std::mem::take(&mut buf);
    buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&20u16.to_le_bytes());
    buf.extend_from_slice(&flags.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0x0021u16.to_le_bytes());
    buf.extend_from_slice(&crc32.to_le_bytes());
    buf.extend_from_slice(&comp_u32.to_le_bytes());
    buf.extend_from_slice(&uncomp_u32.to_le_bytes());
    buf.extend_from_slice(&name_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(name_bytes);
    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&cd_size.to_le_bytes());
    buf.extend_from_slice(&cd_offset.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    Ok((header, buf))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum XmlMode {
    Text,
    TagStart,
    OpenTagName,
    InOpenTag,
    CloseTagName,
    AttrQuote(u8),
    Entity(u8), // 0 for text, otherwise the attribute quotation mark.
    SlashClose,
    Bang,
    CommentDash1,
    Comment,
    CommentEnd1,
    CommentEnd2,
    CdataPrefix(u8),
    Cdata,
    CdataEnd1,
    CdataEnd2,
    Pi,
    PiEnd,
}

/// Lexical QName stack. An end tag must use the opening tag's spelling even
/// when two prefixes have the same namespace URI. A fragment additionally
/// records closes that belong to earlier pieces, in encounter order.
/// Buffers are reused for all rows. Very long names or deep nesting make
/// the writer decline its fast certificate and take the ordinary XML check.
#[derive(Default)]
struct XmlNames {
    open: Vec<u8>,  // ...name, len
    prior: Vec<u8>, // len, name...
    token: Vec<u8>,
}

impl XmlNames {
    const LIMIT: usize = 16 * 1024;

    #[inline]
    fn start(&mut self) -> bool {
        let len = self.token.len();
        if len == 0 || len > u8::MAX as usize || self.open.len() + len + 1 > Self::LIMIT {
            return false;
        }
        self.open.extend_from_slice(&self.token);
        self.open.push(len as u8);
        true
    }

    #[inline]
    fn pop(open: &mut Vec<u8>, name: &[u8]) -> bool {
        let Some(&n) = open.last() else { return false };
        if usize::from(n) != name.len() {
            return false;
        }
        let start = open.len() - name.len() - 1;
        if &open[start..open.len() - 1] != name {
            return false;
        }
        open.truncate(start);
        true
    }

    #[inline]
    fn end(&mut self, fragment: bool) -> bool {
        let name = self.token.trim_ascii_end();
        if name.is_empty() {
            return false;
        }
        if fragment && self.open.is_empty() {
            if self.prior.len() + name.len() + 1 > Self::LIMIT {
                return false;
            }
            self.prior.push(name.len() as u8);
            self.prior.extend_from_slice(name);
            return true;
        }
        Self::pop(&mut self.open, name)
    }

    fn merge(&mut self, next: &Self) -> bool {
        let mut input = next.prior.as_slice();
        while let Some((&len, rest)) = input.split_first() {
            let (end, tail) = rest.split_at(usize::from(len));
            if !Self::pop(&mut self.open, end) {
                return false;
            }
            input = tail;
        }
        if self.open.len() + next.open.len() > Self::LIMIT {
            return false;
        }
        self.open.extend_from_slice(&next.open);
        true
    }
}

/// Lightweight streaming XML well-formedness & UTF-8 checker used during write-out so
/// post-save verification can trust the freshly written `(crc32, uncompressed_size)` without
/// single-core re-decompression and XML re-parsing of 100+ MB worksheets.
pub(super) struct XmlCheckState {
    mode: XmlMode,
    fragment: bool,
    names: XmlNames,
    entity: Vec<u8>,
    depth: i32,
    min_depth: i32,
    min_depth_hits: u32,
    saw_after_min: bool,
    roots: u32,
    closed: bool,
    root_local: [u8; 32],
    root_local_len: usize,
    capturing_root: bool,
    started: bool,
    utf8_tail: [u8; 4],
    utf8_tail_len: usize,
    failed: bool,
}

#[inline(always)]
fn sse2_memchr(needle: u8, hay: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let len = hay.len();
        let ptr = hay.as_ptr();
        let mut i = 0usize;
        if len >= 16 {
            let vn = unsafe { _mm_set1_epi8(needle as i8) };
            while i + 16 <= len {
                let chunk = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
                let mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, vn)) } as u32;
                if mask != 0 {
                    return Some(i + mask.trailing_zeros() as usize);
                }
                i += 16;
            }
        }
        while i < len {
            if unsafe { *ptr.add(i) } == needle {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        hay.iter().position(|&b| b == needle)
    }
}

#[inline(always)]
fn sse2_memchr2(n1: u8, n2: u8, hay: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let len = hay.len();
        let ptr = hay.as_ptr();
        let mut i = 0usize;
        if len >= 16 {
            let v1 = unsafe { _mm_set1_epi8(n1 as i8) };
            let v2 = unsafe { _mm_set1_epi8(n2 as i8) };
            while i + 16 <= len {
                let chunk = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
                let eq = unsafe { _mm_or_si128(_mm_cmpeq_epi8(chunk, v1), _mm_cmpeq_epi8(chunk, v2)) };
                let mask = unsafe { _mm_movemask_epi8(eq) } as u32;
                if mask != 0 {
                    return Some(i + mask.trailing_zeros() as usize);
                }
                i += 16;
            }
        }
        while i < len {
            let b = unsafe { *ptr.add(i) };
            if b == n1 || b == n2 {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        hay.iter().position(|&b| b == n1 || b == n2)
    }
}

#[inline(always)]
fn sse2_memchr3(n1: u8, n2: u8, n3: u8, hay: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let len = hay.len();
        let ptr = hay.as_ptr();
        let mut i = 0usize;
        if len >= 16 {
            let v1 = unsafe { _mm_set1_epi8(n1 as i8) };
            let v2 = unsafe { _mm_set1_epi8(n2 as i8) };
            let v3 = unsafe { _mm_set1_epi8(n3 as i8) };
            while i + 16 <= len {
                let chunk = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
                let eq12 = unsafe { _mm_or_si128(_mm_cmpeq_epi8(chunk, v1), _mm_cmpeq_epi8(chunk, v2)) };
                let eq = unsafe { _mm_or_si128(eq12, _mm_cmpeq_epi8(chunk, v3)) };
                let mask = unsafe { _mm_movemask_epi8(eq) } as u32;
                if mask != 0 {
                    return Some(i + mask.trailing_zeros() as usize);
                }
                i += 16;
            }
        }
        while i < len {
            let b = unsafe { *ptr.add(i) };
            if b == n1 || b == n2 || b == n3 {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        hay.iter().position(|&b| b == n1 || b == n2 || b == n3)
    }
}

impl XmlCheckState {
    pub(super) fn new_document() -> Self {
        Self {
            mode: XmlMode::Text,
            fragment: false,
            names: XmlNames::default(),
            entity: Vec::new(),
            depth: 0,
            min_depth: 0,
            min_depth_hits: 0,
            saw_after_min: false,
            roots: 0,
            closed: false,
            root_local: [0; 32],
            root_local_len: 0,
            capturing_root: false,
            started: false,
            utf8_tail: [0; 4],
            utf8_tail_len: 0,
            failed: false,
        }
    }

    pub(super) fn new_fragment() -> Self {
        let mut s = Self::new_document();
        s.fragment = true;
        s.started = true;
        s
    }

    fn feed_utf8(&mut self, mut bytes: &[u8]) {
        if self.failed || bytes.is_empty() {
            return;
        }
        if self.utf8_tail_len > 0 {
            let need = (4 - self.utf8_tail_len).min(bytes.len());
            self.utf8_tail[self.utf8_tail_len..self.utf8_tail_len + need]
                .copy_from_slice(&bytes[..need]);
            let combined_len = self.utf8_tail_len + need;
            match std::str::from_utf8(&self.utf8_tail[..combined_len]) {
                Ok(s) => {
                    if super::has_illegal_xml_utf8(s.as_bytes()) {
                        self.failed = true;
                        return;
                    }
                    self.utf8_tail_len = 0;
                    bytes = &bytes[need..];
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if valid >= self.utf8_tail_len {
                        if super::has_illegal_xml_utf8(&self.utf8_tail[..valid]) {
                            self.failed = true;
                            return;
                        }
                        let used_from_bytes = valid - self.utf8_tail_len;
                        self.utf8_tail_len = 0;
                        bytes = &bytes[used_from_bytes..];
                    } else if e.error_len().is_some() {
                        self.failed = true;
                        return;
                    } else {
                        self.utf8_tail_len = combined_len;
                        return;
                    }
                }
            }
        }
        match std::str::from_utf8(bytes) {
            Ok(s) => {
                if super::has_illegal_xml_utf8(s.as_bytes()) {
                    self.failed = true;
                }
            }
            Err(e) => {
                if e.error_len().is_some() {
                    self.failed = true;
                } else {
                    let valid = e.valid_up_to();
                    if super::has_illegal_xml_utf8(&bytes[..valid]) {
                        self.failed = true;
                        return;
                    }
                    let rem = &bytes[valid..];
                    self.utf8_tail[..rem.len()].copy_from_slice(rem);
                    self.utf8_tail_len = rem.len();
                }
            }
        }
    }

    pub(super) fn feed(&mut self, mut bytes: &[u8]) {
        if self.failed || bytes.is_empty() {
            return;
        }
        self.feed_utf8(bytes);
        if self.failed {
            return;
        }
        if !self.started {
            self.started = true;
            if !self.fragment && bytes.starts_with(b"\xef\xbb\xbf") {
                bytes = &bytes[3..];
            }
        }
        let mut i = 0usize;
        let len = bytes.len();
        while i < len {
            match self.mode {
                XmlMode::Text => {
                    let next = sse2_memchr2(b'<', b'&', &bytes[i..]);
                    let end = next.map_or(len, |p| i + p);
                    if !self.fragment && self.depth == 0 {
                        if bytes[i..end]
                            .iter()
                            .any(|&b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                        {
                            self.failed = true;
                            return;
                        }
                    } else if self.fragment
                        && self.min_depth_hits > 0
                        && self.depth == self.min_depth
                        && !self.saw_after_min
                        && bytes[i..end]
                            .iter()
                            .any(|&b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                    {
                        self.saw_after_min = true;
                    }
                    if next.is_none() {
                        break;
                    }
                    i = end + 1;
                    if bytes[end] == b'&' {
                        // References cannot be standalone content outside a root.
                        if (!self.fragment && self.depth == 0)
                            || (self.fragment
                                && self.min_depth_hits > 0
                                && self.depth == self.min_depth)
                        {
                            if !self.fragment {
                                self.failed = true;
                                return;
                            }
                            self.saw_after_min = true;
                        }
                        self.entity.clear();
                        self.mode = XmlMode::Entity(0);
                    } else {
                        self.mode = XmlMode::TagStart;
                    }
                }
                XmlMode::TagStart => {
                    let b = bytes[i];
                    self.names.token.clear();
                    i += 1;
                    match b {
                        b'/' => self.mode = XmlMode::CloseTagName,
                        b'?' => self.mode = XmlMode::Pi,
                        b'!' => self.mode = XmlMode::Bang,
                        b'<' | b'>' | b' ' | b'\t' | b'\r' | b'\n' => {
                            self.failed = true;
                            return;
                        }
                        _ => {
                            if !self.fragment && self.closed {
                                self.failed = true;
                                return;
                            }
                            if self.fragment
                                && self.min_depth_hits > 0
                                && self.depth == self.min_depth
                            {
                                self.saw_after_min = true;
                            }
                            self.capturing_root = !self.fragment && self.depth == 0;
                            if self.capturing_root {
                                self.root_local_len = 0;
                                if b != b':' {
                                    self.root_local[0] = b;
                                    self.root_local_len = 1;
                                }
                            }
                            self.names.token.push(b);
                            self.mode = XmlMode::OpenTagName;
                        }
                    }
                }
                XmlMode::OpenTagName => {
                    let b = bytes[i];
                    i += 1;
                    if !matches!(b, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
                        if self.names.token.len() == u8::MAX as usize {
                            self.failed = true;
                            return;
                        }
                        self.names.token.push(b);
                    }
                    match b {
                        b'>' => {
                            if !self.fragment && self.depth == 0 {
                                self.roots += 1;
                            }
                            if !self.names.start() {
                                self.failed = true;
                                return;
                            }
                            self.depth += 1;
                            self.capturing_root = false;
                            self.mode = XmlMode::Text;
                        }
                        b'/' => {
                            self.capturing_root = false;
                            self.mode = XmlMode::SlashClose;
                        }
                        b' ' | b'\t' | b'\r' | b'\n' => {
                            self.capturing_root = false;
                            self.mode = XmlMode::InOpenTag;
                        }
                        b'<' | b'"' | b'\'' => {
                            self.failed = true;
                            return;
                        }
                        b':' if self.capturing_root => {
                            self.root_local_len = 0;
                        }
                        _ => {
                            if self.capturing_root && self.root_local_len < self.root_local.len() {
                                self.root_local[self.root_local_len] = b;
                                self.root_local_len += 1;
                            }
                        }
                    }
                }
                XmlMode::InOpenTag => {
                    // Most attributes are double-quoted; inline SSE2 finds `>`, `"`, `/`
                    // with zero AVX2 call/vzeroupper overhead on short XML attribute runs.
                    let slice = &bytes[i..];
                    let fast = sse2_memchr3(b'>', b'"', b'/', slice);
                    let search_end = fast.unwrap_or(slice.len());
                    let rare = sse2_memchr2(b'\'', b'<', &slice[..search_end]);
                    if let Some(rel) = rare.or(fast) {
                        i += rel;
                        let b = bytes[i];
                        i += 1;
                        match b {
                            b'>' => {
                                if !self.fragment && self.depth == 0 {
                                    self.roots += 1;
                                }
                                if !self.names.start() {
                                    self.failed = true;
                                    return;
                                }
                                self.depth += 1;
                                self.mode = XmlMode::Text;
                            }
                            b'/' => self.mode = XmlMode::SlashClose,
                            b'"' | b'\'' => self.mode = XmlMode::AttrQuote(b),
                            _ => {
                                self.failed = true;
                                return;
                            }
                        }
                    } else {
                        break;
                    }
                }
                XmlMode::AttrQuote(q) => {
                    if let Some(rel) = sse2_memchr3(q, b'<', b'&', &bytes[i..]) {
                        i += rel;
                        if bytes[i] == b'&' {
                            self.entity.clear();
                            self.mode = XmlMode::Entity(q);
                            i += 1;
                            continue;
                        }
                        if bytes[i] == b'<' {
                            self.failed = true;
                            return;
                        }
                        i += 1;
                        self.mode = XmlMode::InOpenTag;
                    } else {
                        break;
                    }
                }
                XmlMode::Entity(q) => {
                    let b = bytes[i];
                    i += 1;
                    if b == b';' {
                        if !std::str::from_utf8(&self.entity).is_ok_and(super::valid_xml_reference)
                        {
                            self.failed = true;
                            return;
                        }
                        self.mode = if q == 0 {
                            XmlMode::Text
                        } else {
                            XmlMode::AttrQuote(q)
                        };
                    } else if self.entity.len() >= 32 {
                        self.failed = true;
                        return;
                    } else {
                        self.entity.push(b);
                    }
                }
                XmlMode::SlashClose => {
                    if bytes[i] != b'>' {
                        self.failed = true;
                        return;
                    }
                    i += 1;
                    if !self.fragment && self.depth == 0 {
                        self.roots += 1;
                        self.closed = true;
                    }
                    self.mode = XmlMode::Text;
                }
                XmlMode::CloseTagName => {
                    let delimiter = sse2_memchr2(b'>', b'<', &bytes[i..]);
                    let n = delimiter.unwrap_or(len - i);
                    if self.names.token.len() + n > u8::MAX as usize {
                        self.failed = true;
                        return;
                    }
                    self.names.token.extend_from_slice(&bytes[i..i + n]);
                    if delimiter.is_some() {
                        i += n;
                        if bytes[i] == b'<' || !self.names.end(self.fragment) {
                            self.failed = true;
                            return;
                        }
                        i += 1;
                        self.depth -= 1;
                        if self.depth < self.min_depth {
                            self.min_depth = self.depth;
                            self.min_depth_hits = 1;
                            self.saw_after_min = false;
                        } else if self.fragment && self.depth == self.min_depth {
                            self.min_depth_hits = self.min_depth_hits.saturating_add(1);
                        }
                        if !self.fragment {
                            if self.depth < 0 {
                                self.failed = true;
                                return;
                            }
                            if self.depth == 0 {
                                self.closed = true;
                            }
                        }
                        self.mode = XmlMode::Text;
                    } else {
                        break;
                    }
                }
                XmlMode::Bang => {
                    let b = bytes[i];
                    i += 1;
                    match b {
                        b'-' => self.mode = XmlMode::CommentDash1,
                        b'[' => self.mode = XmlMode::CdataPrefix(0),
                        _ => {
                            self.failed = true;
                            return;
                        }
                    }
                }
                XmlMode::CommentDash1 => {
                    if bytes[i] != b'-' {
                        self.failed = true;
                        return;
                    }
                    i += 1;
                    self.mode = XmlMode::Comment;
                }
                XmlMode::Comment => {
                    if let Some(rel) = sse2_memchr(b'-', &bytes[i..]) {
                        i += rel + 1;
                        self.mode = XmlMode::CommentEnd1;
                    } else {
                        break;
                    }
                }
                XmlMode::CommentEnd1 => {
                    let b = bytes[i];
                    i += 1;
                    self.mode = if b == b'-' {
                        XmlMode::CommentEnd2
                    } else {
                        XmlMode::Comment
                    };
                }
                XmlMode::CommentEnd2 => {
                    let b = bytes[i];
                    i += 1;
                    if b == b'>' {
                        self.mode = XmlMode::Text;
                    } else {
                        self.failed = true;
                        return;
                    }
                }
                XmlMode::CdataPrefix(step) => {
                    const CDATA: &[u8; 6] = b"CDATA[";
                    if bytes[i] != CDATA[step as usize] {
                        self.failed = true;
                        return;
                    }
                    i += 1;
                    if step == 5 {
                        if !self.fragment && self.depth == 0 {
                            self.failed = true;
                            return;
                        }
                        if self.fragment
                            && self.min_depth_hits > 0
                            && self.depth == self.min_depth
                        {
                            self.saw_after_min = true;
                        }
                        self.mode = XmlMode::Cdata;
                    } else {
                        self.mode = XmlMode::CdataPrefix(step + 1);
                    }
                }
                XmlMode::Cdata => {
                    if let Some(rel) = bytes[i..].iter().position(|&b| b == b']') {
                        i += rel + 1;
                        self.mode = XmlMode::CdataEnd1;
                    } else {
                        break;
                    }
                }
                XmlMode::CdataEnd1 => {
                    let b = bytes[i];
                    i += 1;
                    self.mode = if b == b']' {
                        XmlMode::CdataEnd2
                    } else {
                        XmlMode::Cdata
                    };
                }
                XmlMode::CdataEnd2 => {
                    let b = bytes[i];
                    i += 1;
                    self.mode = match b {
                        b'>' => XmlMode::Text,
                        b']' => XmlMode::CdataEnd2,
                        _ => XmlMode::Cdata,
                    };
                }
                XmlMode::Pi => {
                    if let Some(rel) = bytes[i..].iter().position(|&b| b == b'?') {
                        i += rel + 1;
                        self.mode = XmlMode::PiEnd;
                    } else {
                        break;
                    }
                }
                XmlMode::PiEnd => {
                    let b = bytes[i];
                    i += 1;
                    self.mode = match b {
                        b'>' => XmlMode::Text,
                        b'?' => XmlMode::PiEnd,
                        _ => XmlMode::Pi,
                    };
                }
            }
        }
    }

    pub(super) fn finish_document(&self, expected_root: Option<&str>) -> bool {
        !self.failed
            && self.utf8_tail_len == 0
            && self.mode == XmlMode::Text
            && self.depth == 0
            && self.names.open.is_empty()
            && self.roots == 1
            && self.closed
            && expected_root.is_none_or(|e| &self.root_local[..self.root_local_len] == e.as_bytes())
    }

    pub(super) fn finish_fragment(&self) -> bool {
        !self.failed
            && self.utf8_tail_len == 0
            && self.mode == XmlMode::Text
            && self.depth == 0
            && self.min_depth == 0
            && self.names.open.is_empty()
            && self.names.prior.is_empty()
    }

    /// Combine a speculatively validated fragment chunk (`next`, started in `XmlMode::Text`
    /// at relative depth 0) into a running document-mode `XmlCheckState`.
    /// Fails closed (marks `self.failed = true`) on any mid-tag/mid-UTF-8/mid-comment split,
    /// negative depth, multiple roots, or trailing content after root close.
    pub(super) fn merge_speculative(&mut self, next: &Self) -> bool {
        if self.failed
            || next.failed
            || next.mode != XmlMode::Text
            || next.utf8_tail_len != 0
            || self.mode != XmlMode::Text
            || self.utf8_tail_len != 0
            || self.closed
            || self.depth <= 0
        {
            self.failed = true;
            return false;
        }
        let actual_min = self.depth + next.min_depth;
        if actual_min < 0 || !self.names.merge(&next.names) {
            self.failed = true;
            return false;
        }
        if actual_min == 0 {
            if next.min_depth_hits != 1
                || next.saw_after_min
                || self.depth + next.depth != 0
            {
                self.failed = true;
                return false;
            }
            self.depth = 0;
            self.closed = true;
        } else {
            self.depth += next.depth;
        }
        self.mode = next.mode;
        self.utf8_tail = next.utf8_tail;
        self.utf8_tail_len = next.utf8_tail_len;
        true
    }
}

pub(super) struct VerifiedXmlWriter<W> {
    inner: W,
    crc: flate2::Crc,
    size: u64,
    check: XmlCheckState,
}

impl<W: Write> VerifiedXmlWriter<W> {
    pub(super) fn new(inner: W) -> Self {
        Self {
            inner,
            crc: flate2::Crc::new(),
            size: 0,
            check: XmlCheckState::new_document(),
        }
    }

    pub(super) fn finish(mut self, expected_root: Option<&str>) -> Result<Option<(u32, u64)>> {
        self.inner.flush()?;
        Ok(self
            .check
            .finish_document(expected_root)
            .then_some((self.crc.sum(), self.size)))
    }
}

impl<W: Write> Write for VerifiedXmlWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write_all(buf)?;
        self.crc.update(buf);
        self.size += buf.len() as u64;
        self.check.feed(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct CrcWriter<W> {
    inner: W,
    crc: flate2::Crc,
    size: u64,
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write_all(buf)?;
        self.crc.update(buf);
        self.size += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Stream a producer into persistent-pool parallel RFC 1951 deflate workers (overlapping
/// production with compression and speculative parallel XML well-formedness verification
/// across cores), and splice the resulting chunks directly into `out` via `raw_copy_file`.
///
/// Returns:
/// - `Ok(None)` if `producer` returned `Ok(false)` (unsupported stream -> caller falls back).
/// - `Ok(Some(trusted_sig))` if written; `trusted_sig` is `Some((crc32, size))` when XML check passed.
#[cfg(test)]
pub(super) fn write_parallel_deflate_entry<W: Write + std::io::Seek>(
    out: &mut ZipWriter<W>,
    part: &str,
    level: u32,
    expected_root: Option<&str>,
    producer: impl FnOnce(&mut dyn Write) -> Result<bool>,
) -> Result<Option<Option<(u32, u64)>>> {
    write_parallel_deflate_entry_impl(out, part, level, expected_root, None, None, true, producer)
}

pub(super) fn write_parallel_deflate_entry_hinted<W: Write + std::io::Seek>(
    out: &mut ZipWriter<W>,
    part: &str,
    level: u32,
    expected_root: Option<&str>,
    size_hint: Option<u64>,
    max_workers: Option<usize>,
    producer: impl FnOnce(&mut dyn Write) -> Result<bool>,
) -> Result<Option<Option<(u32, u64)>>> {
    write_parallel_deflate_entry_impl(
        out,
        part,
        level,
        expected_root,
        size_hint,
        max_workers,
        true,
        producer,
    )
}

/// Same parallel RFC 1951 deflate pipeline as `write_parallel_deflate_entry_hinted`, but skips
/// `XmlCheckState` re-lexing over untouched verbatim passthrough bytes (callers MUST validate
/// newly emitted XML fragments independently and gate `trusted_parts` on that check).
pub(super) fn write_parallel_deflate_entry_passthrough<W: Write + std::io::Seek>(
    out: &mut ZipWriter<W>,
    part: &str,
    level: u32,
    size_hint: Option<u64>,
    max_workers: Option<usize>,
    producer: impl FnOnce(&mut dyn Write) -> Result<bool>,
) -> Result<Option<Option<(u32, u64)>>> {
    write_parallel_deflate_entry_impl(
        out,
        part,
        level,
        None,
        size_hint,
        max_workers,
        false,
        producer,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_parallel_deflate_entry_impl<W: Write + std::io::Seek>(
    out: &mut ZipWriter<W>,
    part: &str,
    level: u32,
    expected_root: Option<&str>,
    size_hint: Option<u64>,
    max_workers: Option<usize>,
    verify_xml: bool,
    producer: impl FnOnce(&mut dyn Write) -> Result<bool>,
) -> Result<Option<Option<(u32, u64)>>> {
    use std::collections::VecDeque;
    use std::sync::{Condvar, Mutex};

    const MIN_CHUNK_BYTES: usize = 512 * 1024;
    const DEFAULT_CHUNK_BYTES: usize = 1024 * 1024;
    const IN_MEM_COMPRESSED_CAP: u64 = 32 * 1024 * 1024;

    let is_autosave = super::AUTOSAVE.get();
    let budget_threads = super::save_parallelism(2);
    let effective_max = if is_autosave {
        budget_threads.min(max_workers.unwrap_or(2)).clamp(1, 2)
    } else {
        budget_threads.min(max_workers.unwrap_or(8)).clamp(1, 8)
    };
    // Stream straight into `out` on the caller thread for small entries (< 1 MiB),
    // single-worker budgets, or when autosave has no free parallel helpers.
    if effective_max <= 1
        || max_workers == Some(1)
        || size_hint.is_some_and(|sz| sz < (MIN_CHUNK_BYTES as u64) * 2)
        || (is_autosave && crate::parallel_budget::available_helpers() == 0)
    {
        out.start_file(
            part,
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(i64::from(level))),
        )?;
        if verify_xml {
            let mut writer = VerifiedXmlWriter::new(&mut *out);
            if !producer(&mut writer)? {
                out.abort_file()?;
                return Ok(None);
            }
            return Ok(Some(writer.finish(expected_root)?));
        } else {
            let mut writer = CrcWriter {
                inner: &mut *out,
                crc: flate2::Crc::new(),
                size: 0,
            };
            if !producer(&mut writer)? {
                out.abort_file()?;
                return Ok(None);
            }
            writer.flush()?;
            return Ok(Some(Some((writer.crc.sum(), writer.size))));
        }
    }

    // During autosave, cap total threads (caller producer + deflate helpers) to `effective_max`
    // (<= 2) so autosave never exceeds 2 BELOW_NORMAL threads.
    let total_threads = if is_autosave {
        effective_max
            .min(crate::formula::pool::max_workers())
            .max(1)
    } else {
        (effective_max + 1)
            .min(crate::formula::pool::max_workers())
            .max(1)
    };
    let workers = if is_autosave {
        total_threads.saturating_sub(1).max(1)
    } else {
        effective_max
    };
    let chunk_bytes = match size_hint {
        Some(sz) if sz >= (MIN_CHUNK_BYTES as u64) * 2 => {
            ((sz as usize) / ((workers * 2).max(2))).clamp(MIN_CHUNK_BYTES, DEFAULT_CHUNK_BYTES)
        }
        _ => DEFAULT_CHUNK_BYTES,
    };

    struct QueueState {
        items: VecDeque<(usize, Vec<u8>, bool)>,
        closed: bool,
        aborted: bool,
    }
    struct Queue {
        state: Mutex<QueueState>,
        not_empty: Condvar,
        max_depth: usize,
    }
    impl Queue {
        /// Enqueue a chunk without ever blocking the producer thread (`tid == 0`).
        /// If the bounded queue is full, pops and returns one queued chunk for `tid == 0`
        /// to compress inline — guaranteeing deadlock-freedom even when zero helpers join.
        fn push_or_steal(
            &self,
            seq: usize,
            data: Vec<u8>,
            is_last: bool,
        ) -> Option<(usize, Vec<u8>, bool)> {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.aborted {
                return None;
            }
            let stolen = if g.items.len() >= self.max_depth {
                g.items.pop_front()
            } else {
                None
            };
            g.items.push_back((seq, data, is_last));
            self.not_empty.notify_one();
            stolen
        }
        fn pop(&self) -> Option<(usize, Vec<u8>, bool)> {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if g.aborted {
                    return None;
                }
                if let Some(item) = g.items.pop_front() {
                    return Some(item);
                }
                if g.closed {
                    return None;
                }
                g = self.not_empty.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        }
        fn close(&self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            self.not_empty.notify_all();
        }
        fn abort(&self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.aborted = true;
            g.items.clear();
            self.not_empty.notify_all();
        }
    }

    struct CompletedChunk {
        result: Result<(Vec<u8>, u32)>,
        raw_len: u64,
        xml_chunk: Option<XmlCheckState>,
    }

    // Compression may finish out of order. Hold completed chunks in `pending` and drain
    // contiguous `sequence` runs immediately inside the lock (no waiting Condvar -> zero stalls).
    struct StagedEntry {
        mem_chunks: Vec<Vec<u8>>,
        file: Option<File>,
        scratch: Option<tempfile::TempDir>,
        pending: BTreeMap<usize, CompletedChunk>,
        sequence: usize,
        crc: u32,
        bytes: u64,
        compressed: u64,
        xml_doc: Option<XmlCheckState>,
        error: Option<anyhow::Error>,
    }

    let queue = Queue {
        state: Mutex::new(QueueState {
            items: VecDeque::new(),
            closed: false,
            aborted: false,
        }),
        not_empty: Condvar::new(),
        max_depth: workers * 2,
    };
    let staged = Mutex::new(StagedEntry {
        mem_chunks: Vec::new(),
        file: None,
        scratch: None,
        pending: BTreeMap::new(),
        sequence: 0,
        crc: 0,
        bytes: 0,
        compressed: 0,
        xml_doc: None,
        error: None,
    });
    let header_bytes = 30 + part.len() as u64;

    let process_chunk = |seq: usize, data: Vec<u8>, is_last: bool| {
        let raw_len = data.len() as u64;
        let xml_chunk = if verify_xml {
            let mut c = if seq == 0 {
                XmlCheckState::new_document()
            } else {
                XmlCheckState::new_fragment()
            };
            c.feed(&data);
            Some(c)
        } else {
            None
        };
        let result = deflate_raw_chunk(&data, level, is_last);
        drop(data);
        let mut entry = staged.lock().unwrap_or_else(|e| e.into_inner());
        entry.pending.insert(
            seq,
            CompletedChunk {
                result,
                raw_len,
                xml_chunk,
            },
        );
        loop {
            let seq = entry.sequence;
            let Some(done) = entry.pending.remove(&seq) else {
                break;
            };
            if entry.error.is_none() {
                if let Some(chunk_xml) = done.xml_chunk {
                    if entry.sequence == 0 {
                        entry.xml_doc = Some(chunk_xml);
                    } else if let Some(doc) = entry.xml_doc.as_mut() {
                        doc.merge_speculative(&chunk_xml);
                    }
                }
                let written = (|| -> Result<()> {
                    let (compressed, crc) = done.result?;
                    let comp_len = compressed.len() as u64;
                    if entry.file.is_none()
                        && entry.compressed + comp_len <= IN_MEM_COMPRESSED_CAP
                    {
                        entry.mem_chunks.push(compressed);
                    } else {
                        if entry.file.is_none() {
                            let scratch = super::private_workbook_dir()?;
                            let mut file = tempfile::tempfile_in(scratch.path())?;
                            std::io::Seek::seek(
                                &mut file,
                                std::io::SeekFrom::Start(header_bytes),
                            )?;
                            for prev in entry.mem_chunks.drain(..) {
                                file.write_all(&prev)?;
                            }
                            entry.file = Some(file);
                            entry.scratch = Some(scratch);
                        }
                        entry.file.as_mut().unwrap().write_all(&compressed)?;
                    }
                    entry.crc = crc32_combine(entry.crc, crc, done.raw_len);
                    entry.bytes += done.raw_len;
                    entry.compressed += comp_len;
                    Ok(())
                })();
                entry.error = written.err();
            }
            entry.sequence += 1;
        }
    };

    struct PipeWriter<'a, F> {
        queue: &'a Queue,
        process_chunk: &'a F,
        current: Vec<u8>,
        pending: Option<Vec<u8>>,
        chunk_bytes: usize,
        seq: usize,
        dispatched: bool,
        verify_xml: bool,
    }
    impl<F: Fn(usize, Vec<u8>, bool)> PipeWriter<'_, F> {
        fn queue_chunk(&mut self, data: Vec<u8>, is_last: bool) {
            let seq = self.seq;
            self.seq += 1;
            if let Some((s, d, last)) = self.queue.push_or_steal(seq, data, is_last) {
                (self.process_chunk)(s, d, last);
            }
        }

        fn dispatch_if_ready(&mut self) {
            if let Some(prev) = self.pending.take() {
                self.dispatched = true;
                self.queue_chunk(prev, false);
            }
            let len = self.current.len();
            let split_at = if self.verify_xml {
                // Prefer splitting immediately after a `>` tag boundary near the end of the chunk
                // so speculative parallel XML validation lands cleanly in `XmlMode::Text` with
                // zero UTF-8 tail carry.
                let search_lo = len.saturating_sub(4096);
                self.current[search_lo..]
                    .iter()
                    .rposition(|&b| b == b'>')
                    .map(|rel| search_lo + rel + 1)
                    .filter(|&at| at > 0 && at < len)
            } else {
                None
            };
            let mut next_buf = Vec::with_capacity(self.chunk_bytes + 4096);
            if let Some(at) = split_at {
                next_buf.extend_from_slice(&self.current[at..]);
                self.current.truncate(at);
            }
            let finished = std::mem::replace(&mut self.current, next_buf);
            self.pending = Some(finished);
        }
    }
    impl<F: Fn(usize, Vec<u8>, bool)> Write for PipeWriter<'_, F> {
        fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize> {
            let total = buf.len();
            let chunk_bytes = self.chunk_bytes;
            while !buf.is_empty() {
                let space = chunk_bytes.saturating_sub(self.current.len());
                if space == 0 {
                    self.dispatch_if_ready();
                    continue;
                }
                let take = buf.len().min(space);
                self.current.extend_from_slice(&buf[..take]);
                buf = &buf[take..];
                if self.current.len() >= chunk_bytes {
                    self.dispatch_if_ready();
                }
            }
            Ok(total)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Thread-confined wrapper allowing a non-`Send`/`Sync` `FnOnce` producer to execute
    /// strictly on `tid == 0` (the calling thread) inside `formula::pool::run_parallel`.
    struct CallerOnly<T> {
        owner: std::thread::ThreadId,
        inner: std::cell::UnsafeCell<Option<T>>,
    }
    // SAFETY: `take()` asserts `current().id() == self.owner`, so `T` is only ever accessed on
    // its originating thread (where `run_parallel` runs `tid == 0` strictly once).
    unsafe impl<T> Sync for CallerOnly<T> {}
    impl<T> CallerOnly<T> {
        fn new(val: T) -> Self {
            Self {
                owner: std::thread::current().id(),
                inner: std::cell::UnsafeCell::new(Some(val)),
            }
        }
        fn take(&self) -> Option<T> {
            assert_eq!(
                std::thread::current().id(),
                self.owner,
                "CallerOnly accessed off owner thread"
            );
            unsafe { (*self.inner.get()).take() }
        }
    }

    struct AbortGuard<'a> {
        queue: &'a Queue,
        disarmed: bool,
    }
    impl Drop for AbortGuard<'_> {
        fn drop(&mut self) {
            if !self.disarmed {
                self.queue.abort();
            }
        }
    }

    let producer_cell = CallerOnly::new(producer);
    let outcome: Mutex<Result<Option<Option<Vec<u8>>>>> = Mutex::new(Ok(None));

    crate::formula::pool::run_parallel(total_threads, |tid| {
        if tid == 0 {
            let mut guard = AbortGuard {
                queue: &queue,
                disarmed: false,
            };
            let initial_cap = size_hint
                .map(|sz| (sz as usize + 64).min(chunk_bytes + 4096))
                .unwrap_or(64 * 1024);
            let mut pw = PipeWriter {
                queue: &queue,
                process_chunk: &process_chunk,
                current: Vec::with_capacity(initial_cap),
                pending: None,
                chunk_bytes,
                seq: 0,
                dispatched: false,
                verify_xml,
            };
            let prod = producer_cell.take().expect("producer ran once");
            match prod(&mut pw) {
                Ok(true) => {
                    if !pw.dispatched && pw.pending.is_none() {
                        *outcome.lock().unwrap_or_else(|e| e.into_inner()) =
                            Ok(Some(Some(pw.current)));
                        queue.close();
                        guard.disarmed = true;
                        return;
                    } else if !pw.dispatched && pw.current.is_empty() {
                        *outcome.lock().unwrap_or_else(|e| e.into_inner()) =
                            Ok(Some(pw.pending.take()));
                        queue.close();
                        guard.disarmed = true;
                        return;
                    } else {
                        if let Some(prev) = pw.pending.take() {
                            let is_last = pw.current.is_empty();
                            pw.queue_chunk(prev, is_last);
                        }
                        if !pw.current.is_empty() {
                            let last = std::mem::take(&mut pw.current);
                            pw.queue_chunk(last, true);
                        }
                        *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Ok(Some(None));
                        queue.close();
                        guard.disarmed = true;
                    }
                }
                Ok(false) => {
                    *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Ok(None);
                    queue.abort();
                    guard.disarmed = true;
                    return;
                }
                Err(e) => {
                    *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Err(e);
                    queue.abort();
                    guard.disarmed = true;
                    return;
                }
            }
            // Help drain any remaining queued chunks alongside persistent pool workers.
            while let Some((seq, data, is_last)) = queue.pop() {
                process_chunk(seq, data, is_last);
            }
        } else {
            while let Some((seq, data, is_last)) = queue.pop() {
                process_chunk(seq, data, is_last);
            }
        }
    });

    let Some(single_buf) = outcome.into_inner().unwrap()? else {
        return Ok(None);
    };

    if let Some(data) = single_buf {
        let mut crc = flate2::Crc::new();
        crc.update(&data);
        let sig = (crc.sum(), data.len() as u64);
        out.start_file(
            part,
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(i64::from(level))),
        )?;
        out.write_all(&data)?;
        if verify_xml {
            let mut check = XmlCheckState::new_document();
            check.feed(&data);
            return Ok(Some(check.finish_document(expected_root).then_some(sig)));
        }
        return Ok(Some(Some(sig)));
    }

    let entry = staged.into_inner().unwrap();
    if let Some(error) = entry.error {
        return Err(error);
    }
    if let Some(mut file) = entry.file {
        let (header, directory) = deflate_zip_envelope(part, entry.crc, entry.bytes, entry.compressed)?;
        file.write_all(&directory)?;
        std::io::Seek::rewind(&mut file)?;
        file.write_all(&header)?;
        std::io::Seek::rewind(&mut file)?;
        let mut mini_zip = ZipArchive::new(file)?;
        out.raw_copy_file(mini_zip.by_index_raw(0)?)?;
    } else {
        anyhow::ensure!(!entry.mem_chunks.is_empty(), "压缩工作表未生成 ZIP 条目");
        write_precompressed_chunks_to(out, part, entry.crc, entry.bytes, &entry.mem_chunks)?;
    }
    if !verify_xml {
        return Ok(Some(Some((entry.crc, entry.bytes))));
    }
    let xml_valid = entry
        .xml_doc
        .as_ref()
        .is_some_and(|doc| doc.finish_document(expected_root));
    Ok(Some(xml_valid.then_some((entry.crc, entry.bytes))))
}

/// Deflate an in-memory XML payload in parallel chunks using the persistent core worker pool
/// (avoiding ephemeral OS threads per save for large `sharedStrings.xml` parts).
pub(super) fn write_parallel_deflate_slice<W: Write + std::io::Seek>(
    out: &mut ZipWriter<W>,
    part: &str,
    level: u32,
    expected_root: Option<&str>,
    data: &[u8],
) -> Result<Option<(u32, u64)>> {
    const CHUNK_BYTES: usize = 1024 * 1024;
    let is_autosave = super::AUTOSAVE.get();
    let max_threads = super::save_parallelism(2).min(8);
    if max_threads <= 1
        || data.len() < CHUNK_BYTES * 2
        || (is_autosave && crate::parallel_budget::available_helpers() == 0)
    {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let sig = (crc.sum(), data.len() as u64);
        out.start_file(
            part,
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(i64::from(level))),
        )?;
        out.write_all(data)?;
        let mut check = XmlCheckState::new_document();
        check.feed(data);
        return Ok(check.finish_document(expected_root).then_some(sig));
    }
    // Split on `>` tag boundaries near CHUNK_BYTES so speculative parallel XML validation
    // runs in the same cache-hot worker pass as deflate + CRC32.
    let mut chunks: Vec<&[u8]> = Vec::with_capacity(data.len() / CHUNK_BYTES + 2);
    let mut pos = 0usize;
    while pos < data.len() {
        let rem = data.len() - pos;
        if rem <= CHUNK_BYTES + 4096 {
            chunks.push(&data[pos..]);
            break;
        }
        let target = pos + CHUNK_BYTES;
        let search_lo = target.saturating_sub(4096).max(pos);
        let end = data[search_lo..target]
            .iter()
            .rposition(|&b| b == b'>')
            .map(|rel| search_lo + rel + 1)
            .filter(|&e| e > pos)
            .unwrap_or(target);
        chunks.push(&data[pos..end]);
        pos = end;
    }
    let num_chunks = chunks.len();
    let workers = max_threads
        .min(crate::formula::pool::max_workers())
        .min(num_chunks);
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<Result<(Vec<u8>, u32, u64, XmlCheckState)>>>> =
        (0..num_chunks).map(|_| std::sync::Mutex::new(None)).collect();
    crate::formula::pool::run_parallel(workers, |_| loop {
        let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(&chunk) = chunks.get(idx) else {
            break;
        };
        let is_last = idx + 1 == num_chunks;
        let mut check = if idx == 0 {
            XmlCheckState::new_document()
        } else {
            XmlCheckState::new_fragment()
        };
        check.feed(chunk);
        let res = deflate_raw_chunk(chunk, level, is_last)
            .map(|(comp, crc)| (comp, crc, chunk.len() as u64, check));
        *slots[idx].lock().unwrap() = Some(res);
    });
    let mut total_crc = 0u32;
    let mut total_len = 0u64;
    let mut comp_slices = Vec::with_capacity(num_chunks);
    let mut xml_doc: Option<XmlCheckState> = None;
    for (idx, slot) in slots.into_iter().enumerate() {
        let (comp, crc, raw_len, check) = slot.into_inner().unwrap().unwrap()?;
        if idx == 0 {
            xml_doc = Some(check);
        } else if let Some(doc) = xml_doc.as_mut() {
            doc.merge_speculative(&check);
        }
        total_crc = if total_len == 0 {
            crc
        } else {
            crc32_combine(total_crc, crc, raw_len)
        };
        total_len += raw_len;
        comp_slices.push(comp);
    }
    write_precompressed_chunks_to(out, part, total_crc, total_len, &comp_slices)?;
    let xml_ok = xml_doc
        .as_ref()
        .is_some_and(|doc| doc.finish_document(expected_root));
    Ok(xml_ok.then_some((total_crc, total_len)))
}

#[inline]
fn push_u32(out: &mut Vec<u8>, mut v: u32) {
    let mut tmp = [0u8; 10];
    let mut len = 0usize;
    loop {
        tmp[len] = b'0' + (v % 10) as u8;
        len += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for i in (0..len).rev() {
        out.push(tmp[i]);
    }
}

#[inline]
fn push_u16(out: &mut Vec<u8>, v: u16) {
    push_u32(out, u32::from(v));
}

#[inline]
fn push_i64(out: &mut Vec<u8>, v: i64) {
    let mut mag = if v < 0 {
        out.push(b'-');
        v.unsigned_abs()
    } else {
        v as u64
    };
    let mut tmp = [0u8; 20];
    let mut len = 0usize;
    loop {
        tmp[len] = b'0' + (mag % 10) as u8;
        len += 1;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    for i in (0..len).rev() {
        out.push(tmp[i]);
    }
}

#[inline]
pub(super) fn push_f64_xml(out: &mut Vec<u8>, n: f64) {
    let n = if n == 0.0 { 0.0 } else { n };
    let iv = n as i64;
    if (iv as f64) == n && iv.unsigned_abs() < 10_000_000_000_000_000 {
        push_i64(out, iv);
    } else {
        let _ = serde_json::to_writer(out, &n);
    }
}

#[inline]
fn push_pt_2dec(out: &mut Vec<u8>, px: f32) {
    let pt = f64::from(px * 72.0 / 96.0);
    let scaled = pt * 100.0;
    let rounded = scaled.round();
    if pt >= 0.0 && pt < 1_000_000.0 && (scaled - rounded).abs() < 1e-3 {
        let centi = rounded as u64;
        push_i64(out, (centi / 100) as i64);
        out.push(b'.');
        out.push(b'0' + ((centi / 10) % 10) as u8);
        out.push(b'0' + (centi % 10) as u8);
    } else {
        let _ = write!(out, "{:.2}", px * 72.0 / 96.0);
    }
}

#[inline]
fn push_a1(out: &mut Vec<u8>, row: u32, col: u32) {
    let mut c = col + 1;
    let mut col_tmp = [0u8; 4];
    let mut clen = 0usize;
    while c > 0 {
        let rem = ((c - 1) % 26) as u8;
        col_tmp[clen] = b'A' + rem;
        clen += 1;
        c = (c - 1) / 26;
    }
    for i in (0..clen).rev() {
        out.push(col_tmp[i]);
    }
    push_u32(out, row + 1);
}

#[inline]
pub(super) fn format_a1_buf(row: u32, col: u32, buf: &mut [u8; 16]) -> &str {
    let mut c = col + 1;
    let mut col_tmp = [0u8; 4];
    let mut clen = 0usize;
    while c > 0 {
        let rem = ((c - 1) % 26) as u8;
        col_tmp[clen] = b'A' + rem;
        clen += 1;
        c = (c - 1) / 26;
    }
    let mut pos = 0usize;
    for i in (0..clen).rev() {
        buf[pos] = col_tmp[i];
        pos += 1;
    }
    let mut r = row + 1;
    let mut row_tmp = [0u8; 10];
    let mut rlen = 0usize;
    while r > 0 {
        row_tmp[rlen] = b'0' + (r % 10) as u8;
        rlen += 1;
        r /= 10;
    }
    for i in (0..rlen).rev() {
        buf[pos] = row_tmp[i];
        pos += 1;
    }
    // SAFETY: only ASCII uppercase letters and digits were written.
    unsafe { std::str::from_utf8_unchecked(&buf[..pos]) }
}

fn declare_sst(xml: &mut String, part: &str) -> Result<()> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let expected_root = if part == super::dynamic::RELS {
        "Relationships"
    } else {
        "Types"
    };
    anyhow::ensure!(root.tag_name().name() == expected_root, "共享字符串清单无效");
    let bounds = root.range();
    let root_slice = &xml[bounds.clone()];
    let root_qname = root_slice
        .strip_prefix('<')
        .and_then(|s| s.split(|c: char| c.is_whitespace() || c == '>' || c == '/').next())
        .filter(|s| !s.is_empty())
        .context("共享字符串清单无效")?;
    let pfx = root_qname
        .split_once(':')
        .map(|(p, _)| format!("{p}:"))
        .unwrap_or_default();
    let record = if part == super::dynamic::RELS {
        if root.children().any(|r| r.unqualified_attr("Type") == Some(SST_REL)) {
            return Ok(());
        }
        let mut n = 1usize;
        let id = loop {
            let candidate = format!("rId{n}");
            if !root.children().any(|r| r.unqualified_attr("Id") == Some(&candidate)) {
                break candidate;
            }
            n += 1;
        };
        format!("<{pfx}Relationship Id=\"{id}\" Type=\"{SST_REL}\" Target=\"sharedStrings.xml\"/>")
    } else {
        if root
            .children()
            .any(|r| r.unqualified_attr("PartName") == Some("/xl/sharedStrings.xml"))
        {
            return Ok(());
        }
        format!("<{pfx}Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"{SST_CONTENT_TYPE}\"/>")
    };
    if root_slice.ends_with("/>") {
        let replacement = format!(">{record}</{root_qname}>");
        xml.replace_range(bounds.end - 2..bounds.end, &replacement);
    } else {
        let close_tag = format!("</{root_qname}");
        let rel = root_slice
            .rfind(&close_tag)
            .or_else(|| root_slice.rfind("</"))
            .context("共享字符串清单无效")?;
        xml.insert_str(bounds.start + rel, &record);
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct SheetSstLookup<'a> {
    str_map: &'a FxHashMap<&'a str, u32>,
    ptr_map: &'a FxHashMap<(usize, usize), u32>,
}

impl<'a> SheetSstLookup<'a> {
    #[inline]
    pub(super) fn from_fx_maps(
        str_map: &'a FxHashMap<&'a str, u32>,
        ptr_map: &'a FxHashMap<(usize, usize), u32>,
    ) -> Self {
        Self { str_map, ptr_map }
    }

    #[inline]
    pub(super) fn get_arc(&self, s: &std::sync::Arc<str>) -> Option<u32> {
        let key = (s.as_ptr() as usize, s.len());
        self.ptr_map
            .get(&key)
            .copied()
            .or_else(|| self.str_map.get(s.as_ref()).copied())
    }
}

// Only the root start tag is parsed when appending. Keep quote style,
// namespace declarations and extension attributes byte-for-byte.
fn append_sst_open(xml: &mut String, header: &str) -> Result<()> {
    let opening = header.strip_suffix("/>").or_else(|| header.strip_suffix('>'))
        .context("共享字符串根标签无效")?;
    let isolated = format!("{opening}/>");
    let doc = roxmltree::Document::parse(&isolated)?;
    let mut pos = 0;
    for a in doc.root_element().attributes() {
        if a.namespace().is_none() && matches!(a.name(), "count" | "uniqueCount") {
            xml.push_str(opening[pos..a.range().start].trim_end());
            pos = a.range().end;
        }
    }
    xml.push_str(&opening[pos..]);
    xml.push('>');
    Ok(())
}

struct FreshSst<'a> {
    indices: FxHashMap<&'a str, u32>,
    large_indices: FxHashMap<&'a str, u32>,
    indices_ptr: FxHashMap<(usize, usize), u32>,
    large_indices_ptr: FxHashMap<(usize, usize), u32>,
    xml: Vec<u8>,
    existed_in_zip: bool,
    modified: bool,
}

impl<'a> FreshSst<'a> {
    fn map_for(&self, sheet: &Sheet) -> SheetSstLookup<'_> {
        if sheet.len() < 16_384 {
            SheetSstLookup {
                str_map: &self.indices,
                ptr_map: &self.indices_ptr,
            }
        } else {
            SheetSstLookup {
                str_map: &self.large_indices,
                ptr_map: &self.large_indices_ptr,
            }
        }
    }

    fn scan_sheet_ptrs(sheet: &'a Sheet) -> (bool, FxHashMap<(usize, usize), (u32, &'a str)>, Vec<(usize, usize)>) {
        // Fast FxHashMap defined at module top.
        let is_small = sheet.len() < 16_384;
        let has_spilled = !sheet.spilled.is_empty();
        let has_rich = !sheet.rich.is_empty();
        let mut ptr_counts: FxHashMap<(usize, usize), (u32, &'a str)> = FxHashMap::default();
        let mut order: Vec<(usize, usize)> = Vec::new();
        let mut record_arc = |s: &'a crate::model::CellText| {
            if s.unpaired_units().is_some() {
                return;
            }
            let text: &'a str = s.as_ref();
            let pkey = (text.as_ptr() as usize, text.len());
            match ptr_counts.entry(pkey) {
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    let cnt = &mut e.get_mut().0;
                    if *cnt < 2 {
                        *cnt += 1;
                    }
                }
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert((1, text));
                    order.push(pkey);
                }
            }
        };
        for (pi, page) in sheet.cells().iter_pages() {
            let base = pi * crate::store::PAGE_ROWS;
            for (col, slab) in page.cols.iter_entries() {
                match slab.as_ref() {
                    crate::store::ColSlab::Numbers(_) => continue,
                    crate::store::ColSlab::Values(vs) => {
                        if !has_spilled && !has_rich && let Some((codes, dict)) = vs.dict_text() {
                            let mut seen = [0u8; 256];
                            for &code in codes {
                                if code == 0 {
                                    continue;
                                }
                                let c = &mut seen[code as usize];
                                if *c < 2 {
                                    *c += 1;
                                    if let Value::Text(s) = &dict[code as usize] {
                                        record_arc(s);
                                    }
                                }
                            }
                        } else if let Some(ex) = vs.numeric_with_exceptions() {
                            for &(r_off, ref val) in &ex.exceptions {
                                let Value::Text(s) = val else { continue };
                                if has_spilled || has_rich {
                                    let row = base + u32::from(r_off);
                                    if (has_spilled && sheet.spilled.contains(&CellRef::new(row, col)))
                                        || (has_rich
                                            && sheet
                                                .rich
                                                .get(&(row, col))
                                                .is_some_and(|runs| !runs.is_empty()))
                                    {
                                        continue;
                                    }
                                }
                                record_arc(s);
                            }
                        } else {
                            vs.for_each_view(|r_off, view| {
                                let crate::store::CellView::Value(Value::Text(s)) = view else {
                                    return;
                                };
                                if has_spilled || has_rich {
                                    let row = base + r_off as u32;
                                    if (has_spilled && sheet.spilled.contains(&CellRef::new(row, col)))
                                        || (has_rich
                                            && sheet
                                                .rich
                                                .get(&(row, col))
                                                .is_some_and(|runs| !runs.is_empty()))
                                    {
                                        return;
                                    }
                                }
                                record_arc(s);
                            });
                        }
                    }
                    crate::store::ColSlab::Mixed(cs) => {
                        if let Some(sh) = cs.shared() {
                            // Runs always hold formulas (never enter SST); scan only non-formula overrides.
                            for &(r_off, ref cell) in &sh.overrides {
                                if cell.formula.is_some() {
                                    continue;
                                }
                                let Value::Text(s) = &cell.value else { continue };
                                if has_spilled || has_rich {
                                    let row = base + u32::from(r_off);
                                    if (has_spilled && sheet.spilled.contains(&CellRef::new(row, col)))
                                        || (has_rich
                                            && sheet
                                                .rich
                                                .get(&(row, col))
                                                .is_some_and(|runs| !runs.is_empty()))
                                    {
                                        continue;
                                    }
                                }
                                record_arc(s);
                            }
                        } else if let Some(ex) = cs.numeric_with_exceptions() {
                            for &(r_off, ref cell) in &ex.exceptions {
                                if cell.formula.is_some() {
                                    continue;
                                }
                                let Value::Text(s) = &cell.value else { continue };
                                if has_spilled || has_rich {
                                    let row = base + u32::from(r_off);
                                    if (has_spilled && sheet.spilled.contains(&CellRef::new(row, col)))
                                        || (has_rich
                                            && sheet
                                                .rich
                                                .get(&(row, col))
                                                .is_some_and(|runs| !runs.is_empty()))
                                    {
                                        continue;
                                    }
                                }
                                record_arc(s);
                            }
                        } else {
                            cs.for_each_view(|r_off, view| {
                                let s = match view {
                                    crate::store::CellView::Value(Value::Text(s)) => s,
                                    crate::store::CellView::Cell(cell) if cell.formula.is_none() => {
                                        let Value::Text(s) = &cell.value else { return };
                                        s
                                    }
                                    _ => return,
                                };
                                if has_spilled || has_rich {
                                    let row = base + r_off as u32;
                                    if (has_spilled && sheet.spilled.contains(&CellRef::new(row, col)))
                                        || (has_rich
                                            && sheet
                                                .rich
                                                .get(&(row, col))
                                                .is_some_and(|runs| !runs.is_empty()))
                                    {
                                        return;
                                    }
                                }
                                record_arc(s);
                            });
                        }
                    }
                }
            }
        }
        (is_small, ptr_counts, order)
    }

    fn build(
        zip: Option<&mut ZipArchive<File>>,
        part: &str,
        ordered_sheets: &[(&str, &'a Sheet)],
    ) -> Result<Option<Self>> {
        // Fast FxHashMap/FxHashSet defined at module top.

        // Pass 1: Pointer-dedup scan per sheet (parallel when multiple sheets & >= 32k cells).
        let total_cells: usize = ordered_sheets.iter().map(|(_, s)| s.len()).sum();
        let per_sheet: Vec<(bool, FxHashMap<(usize, usize), (u32, &'a str)>, Vec<(usize, usize)>)> =
            if ordered_sheets.len() >= 2 && total_cells >= 32_768 {
                let workers = super::save_parallelism(4)
                    .min(12)
                    .min(ordered_sheets.len());
                let next_idx = std::sync::atomic::AtomicUsize::new(0);
                let slots: Vec<std::sync::Mutex<Option<(bool, FxHashMap<(usize, usize), (u32, &'a str)>, Vec<(usize, usize)>)>>> =
                    (0..ordered_sheets.len()).map(|_| std::sync::Mutex::new(None)).collect();
                crate::formula::pool::run_parallel(workers, |_| loop {
                    let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&(_, sheet)) = ordered_sheets.get(i) else { break };
                    *slots[i].lock().unwrap() = Some(Self::scan_sheet_ptrs(sheet));
                });
                slots.into_iter().map(|m| m.into_inner().unwrap().unwrap()).collect()
            } else {
                ordered_sheets.iter().map(|&(_, s)| Self::scan_sheet_ptrs(s)).collect()
            };

        let mut large_counts: FxHashMap<&'a str, u32> = FxHashMap::default();
        let mut large_ptr_seen: FxHashMap<(usize, usize), &'a str> = FxHashMap::default();
        let mut large_repeated: Vec<&'a str> = Vec::new();
        let mut small_seen: FxHashSet<&'a str> = FxHashSet::default();
        let mut small_ptr_seen: FxHashMap<(usize, usize), &'a str> = FxHashMap::default();
        let mut small_order: Vec<&'a str> = Vec::new();

        for (is_small, ptr_counts, order) in per_sheet {
            if is_small {
                small_ptr_seen.reserve(order.len());
                for pkey in order {
                    let (_, text) = ptr_counts[&pkey];
                    if let std::collections::hash_map::Entry::Vacant(v) = small_ptr_seen.entry(pkey) {
                        v.insert(text);
                        if small_seen.insert(text) {
                            small_order.push(text);
                        }
                    }
                }
            } else {
                large_ptr_seen.reserve(order.len());
                for pkey in order {
                    let (cnt, text) = ptr_counts[&pkey];
                    large_ptr_seen.entry(pkey).or_insert(text);
                    let sc = large_counts.entry(text).or_insert(0);
                    let was_below = *sc < 2;
                    *sc = sc.saturating_add(cnt);
                    if was_below && *sc >= 2 {
                        large_repeated.push(text);
                    }
                }
            }
        }

        if large_repeated.is_empty() && small_order.is_empty() {
            return Ok(None);
        }

        let mut all_needed: Vec<&'a str> =
            Vec::with_capacity(large_repeated.len() + small_order.len());
        let mut needed_seen: FxHashSet<&'a str> = FxHashSet::default();
        needed_seen.reserve(large_repeated.len() + small_order.len());
        for s in &large_repeated {
            if needed_seen.insert(*s) {
                all_needed.push(*s);
            }
        }
        for s in &small_order {
            if needed_seen.insert(*s) {
                all_needed.push(*s);
            }
        }

        let existed_in_zip = zip
            .as_ref()
            .is_some_and(|z| z.index_for_name(part).is_some());
        // F25：已有 SST 只索引本次需要的串（借用 `needed_seen` 的 `&str`，零 `String` 克隆）；
        // 现有正文在确认确有追加后才拷入输出，`!appended_any` 时完全跳过整份复制。
        let mut existing_body: Option<(String, usize, usize)> = None;
        let mut tail = String::new();
        let mut before_extensions = None;
        let mut next_idx: u32 = 0;
        let mut existing_plain: FxHashMap<&'a str, u32> = FxHashMap::default();
        let mut sst_prefix = String::new();
        let mut root_close = String::from("</sst>");

        if existed_in_zip {
            let mut entry = zip.unwrap().by_name(part)?;
            let bytes = crate::fixups::read_zip_entry_limited(&mut entry, crate::fixups::MAX_SHEET_PART_BYTES)?;
            let existing = super::sheets::decode_xml_part(bytes, part)?;
            // Single-pass streaming scan of existing sharedStrings.xml (no full DOM).
            let text = existing.strip_prefix('\u{feff}').unwrap_or(&existing);
            let bom = existing.len() - text.len();
            let mut reader = quick_xml::Reader::from_str(text);
            let mut depth = 0usize;
            let mut root_end = 0usize;
            let mut saw_root = false;
            let mut cur_si_idx: u32 = 0;
            let mut cur_si_plain = false;
            let mut cur_si_saw_t = false;
            let mut in_plain_t = false;
            let mut cur_t_buf = String::new();
            let mut scope = super::sheets::PartNamespace::default();
            let mut preserve = false;
            loop {
                let start = bom + reader.buffer_position() as usize;
                let ev = reader.read_event()?;
                let end = bom + reader.buffer_position() as usize;
                match ev {
                    quick_xml::events::Event::Start(ref e)
                    | quick_xml::events::Event::Empty(ref e) => {
                        let empty = matches!(ev, quick_xml::events::Event::Empty(_));
                        if depth == 0 {
                            ensure!(
                                !saw_root && e.local_name().as_ref() == "sst",
                                "共享字符串根节点无效"
                            );
                            scope.set_root(e)?;
                            saw_root = true;
                            root_end = end;
                            let qname = e.name().as_ref().to_owned();
                            if let Some((pfx, _)) = qname.split_once(':') {
                                sst_prefix = format!("{pfx}:");
                            }
                            if empty {
                                root_close = format!("</{qname}>");
                                before_extensions = Some(end);
                            } else {
                                root_close.clear();
                                depth = 1;
                            }
                        } else if depth == 1 {
                            // Count only direct native entries. Unknown children
                            // stay byte-for-byte in place and own no string slot.
                            let native = scope.enter(e, !empty && e.local_name().as_ref() == "si")?;
                            if native && e.local_name().as_ref() == "si" {
                                ensure!(before_extensions.is_none(), "共享字符串项目位于扩展之后");
                                preserve = super::sheets::preserve_space(e, scope.root_space);
                                cur_si_idx = next_idx;
                                next_idx =
                                    next_idx.checked_add(1).context("共享字符串索引溢出")?;
                                cur_si_plain = !empty;
                                cur_si_saw_t = false;
                                in_plain_t = false;
                                cur_t_buf.clear();
                                if !empty { depth = 2; }
                            } else {
                                if native && e.local_name().as_ref() == "extLst" {
                                    ensure!(before_extensions.replace(start).is_none(), "共享字符串扩展列表重复");
                                }
                                if !empty { reader.read_to_end(e.name())?; }
                            }
                        } else if depth == 2 {
                            if cur_si_plain
                                && !cur_si_saw_t
                                && e.local_name().as_ref() == "t"
                                && scope.includes(e)?
                            {
                                cur_si_saw_t = true;
                                preserve = super::sheets::preserve_space(e, preserve);
                                if !empty {
                                    in_plain_t = true;
                                }
                            } else {
                                cur_si_plain = false;
                                in_plain_t = false;
                            }
                            if !empty {
                                depth = 3;
                            }
                        } else {
                            cur_si_plain = false;
                            in_plain_t = false;
                            if !empty {
                                depth += 1;
                            }
                        }
                    }
                    quick_xml::events::Event::Text(t) => {
                        if in_plain_t {
                            cur_t_buf.push_str(&t.xml10_content());
                        }
                    }
                    quick_xml::events::Event::GeneralRef(g) => {
                        if in_plain_t {
                            if let Ok(Some(ch)) = g.resolve_char_ref() {
                                cur_t_buf.push(ch);
                            } else {
                                let s = crate::model::resolve_entity(g.as_ref().as_ref());
                                if s.is_empty() {
                                    cur_si_plain = false;
                                    in_plain_t = false;
                                } else {
                                    cur_t_buf.push_str(&s);
                                }
                            }
                        }
                    }
                    quick_xml::events::Event::CData(_) => {
                        if depth >= 2 {
                            cur_si_plain = false;
                            in_plain_t = false;
                        }
                    }
                    quick_xml::events::Event::End(_) => {
                        depth = depth.checked_sub(1).context("共享字符串标签不匹配")?;
                        if depth == 2 {
                            in_plain_t = false;
                        } else if depth == 1 {
                            scope.leave();
                            if cur_si_plain && cur_si_saw_t && existing_plain.len() < needed_seen.len() {
                                let raw = if preserve { cur_t_buf.as_str() }
                                    else { cur_t_buf.trim_matches([' ', '\t', '\r', '\n']) };
                                // Do not match a lossily displayed surrogate to U+FFFD.
                                // Ordinary strings stay borrowed; escapes use the reader's decoder.
                                let decoded = raw.contains("_x").then(|| super::sheets::office_cell_text(raw));
                                if !decoded.as_ref().is_some_and(|v| v.unpaired_units().is_some())
                                    && let Some(&needed) = needed_seen.get(decoded.as_deref().map_or(raw, |s| s.as_ref()))
                                {
                                    existing_plain.entry(needed).or_insert(cur_si_idx);
                                }
                            }
                            cur_si_plain = false;
                            cur_si_saw_t = false;
                            in_plain_t = false;
                        } else if depth == 0 {
                            before_extensions.get_or_insert(start);
                        }
                    }
                    quick_xml::events::Event::Eof => break,
                    _ => {}
                }
            }
            ensure!(saw_root && depth == 0, "共享字符串缺少根标签");
            let at = before_extensions.context("共享字符串缺少闭合标签")?;
            existing_body = Some((existing, root_end, at));
        }

        let mut indices: FxHashMap<&'a str, u32> = FxHashMap::default();
        indices.reserve(all_needed.len());
        let mut appended_any = false;
        for s in all_needed {
            if let Some(&idx) = existing_plain.get(s) {
                indices.insert(s, idx);
                continue;
            }
            let idx = next_idx;
            next_idx = next_idx.checked_add(1).context("共享字符串索引溢出")?;
            indices.insert(s, idx);
            appended_any = true;
            let xml = &mut tail;
            let preserve = s.starts_with(char::is_whitespace)
                || s.ends_with(char::is_whitespace)
                || s.bytes().any(|b| matches!(b, b'\t' | b'\r' | b'\n'));
            xml.push('<');
            xml.push_str(&sst_prefix);
            xml.push_str("si><");
            xml.push_str(&sst_prefix);
            if preserve {
                xml.push_str("t xml:space=\"preserve\">");
            } else {
                xml.push_str("t>");
            }
            xml.push_str(&crate::xml_text::xstring_text(s));
            xml.push_str("</");
            xml.push_str(&sst_prefix);
            xml.push_str("t></");
            xml.push_str(&sst_prefix);
            xml.push_str("si>");
        }

        let mut large_indices: FxHashMap<&'a str, u32> = FxHashMap::default();
        large_indices.reserve(large_repeated.len());
        for s in large_repeated {
            if let Some(&idx) = indices.get(s) {
                large_indices.insert(s, idx);
            }
        }

        let mut indices_ptr: FxHashMap<(usize, usize), u32> = FxHashMap::default();
        indices_ptr.reserve(small_ptr_seen.len() + large_ptr_seen.len());
        let mut large_indices_ptr: FxHashMap<(usize, usize), u32> = FxHashMap::default();
        large_indices_ptr.reserve(large_ptr_seen.len());
        for (pkey, text) in small_ptr_seen {
            if let Some(&idx) = indices.get(text) {
                indices_ptr.insert(pkey, idx);
            }
        }
        for (pkey, text) in large_ptr_seen {
            if let Some(&idx) = indices.get(text) {
                indices_ptr.insert(pkey, idx);
            }
            if let Some(&idx) = large_indices.get(text) {
                large_indices_ptr.insert(pkey, idx);
            }
        }

        let modified = !existed_in_zip || appended_any;
        let final_xml = if modified {
            let mut xml = String::new();
            match existing_body.take() {
                Some((existing, root_end, at)) => {
                    xml.reserve(existing.len() + tail.len() + root_close.len());
                    append_sst_open(&mut xml, &existing[..root_end])?;
                    xml.push_str(&existing[root_end..at]);
                    xml.push_str(&tail);
                    xml.push_str(&root_close);
                    xml.push_str(&existing[at..]);
                }
                None => {
                    xml.reserve(160 + tail.len() + root_close.len());
                    xml.push_str(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><sst xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">",
                    );
                    xml.push_str(&tail);
                    xml.push_str(&root_close);
                }
            }
            xml.into_bytes()
        } else {
            Vec::new()
        };

        Ok(Some(Self {
            indices,
            large_indices,
            indices_ptr,
            large_indices_ptr,
            xml: final_xml,
            existed_in_zip,
            modified,
        }))
    }
}

fn extract_top_level_style_section<'a>(xml: &'a str, tag_name: &str) -> Option<&'a str> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut depth = 0usize;
    let mut sec_start = None;
    loop {
        let start = reader.buffer_position() as usize;
        match reader.read_event().ok()? {
            quick_xml::events::Event::Start(e) => {
                if depth == 1 && e.local_name().as_ref() == tag_name {
                    sec_start = Some(start);
                }
                depth += 1;
            }
            quick_xml::events::Event::Empty(e) => {
                if depth == 1 && e.local_name().as_ref() == tag_name {
                    let end = reader.buffer_position() as usize;
                    return Some(&xml[start..end]);
                }
            }
            quick_xml::events::Event::End(_) => {
                depth = depth.checked_sub(1)?;
                if depth == 1
                    && let Some(ss) = sec_start.take()
                {
                    let end = reader.buffer_position() as usize;
                    return Some(&xml[ss..end]);
                }
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    None
}

/// Namespace declarations and `mc:Ignorable` of the original `<styleSheet>` root. Sections copied
/// verbatim (`dxfs`, `tableStyles`, `colors`, `extLst`) may use prefixes such as `x:` or `xr9:`
/// that only the root declares; without them the rebuilt part is not well-formed.
fn style_root_namespace_attrs(xml: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut reader = quick_xml::Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e)) => {
                for attr in e.attributes().flatten() {
                    let key = attr.key.as_ref();
                    if key.starts_with("xmlns:") || key.ends_with(":Ignorable") {
                        let value = attr.value.replace('"', "&quot;");
                        let _ = write!(out, " {key}=\"{value}\"");
                    }
                }
                return out;
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => return out,
            _ => {}
        }
    }
}

fn extract_dxfs_slice(xml: &str) -> Option<&str> {
    extract_top_level_style_section(xml, "dxfs")
}

fn push_color_tag(
    out: &mut String,
    prefix: &str,
    tag: &str,
    rgb: Option<[u8; 3]>,
    theme: Option<(u8, f32)>,
    indexed: Option<u8>,
) {
    use std::fmt::Write as _;
    if let Some(i) = indexed {
        let _ = write!(out, "<{prefix}{tag} indexed=\"{i}\"/>");
    } else if let Some((idx, tint)) = theme {
        if tint != 0.0 {
            let _ = write!(out, "<{prefix}{tag} theme=\"{idx}\" tint=\"{tint}\"/>");
        } else {
            let _ = write!(out, "<{prefix}{tag} theme=\"{idx}\"/>");
        }
    } else if let Some([r, g, b]) = rgb {
        let _ = write!(out, "<{prefix}{tag} rgb=\"FF{r:02X}{g:02X}{b:02X}\"/>");
    }
}

fn style_ref<'a>(
    wb: &'a Workbook,
    sid: u16,
    fallback: &'a crate::style::CellStyle,
) -> &'a crate::style::CellStyle {
    if wb.styles.is_empty() {
        fallback
    } else {
        wb.styles.get(sid)
    }
}

fn format_font_xml(
    st: &crate::style::CellStyle,
    theme: &crate::style_theme::XfTheme,
    prefix: &str,
    out: &mut String,
) {
    use std::fmt::Write as _;
    out.clear();
    let _ = write!(out, "<{prefix}font>");
    if st.bold {
        let _ = write!(out, "<{prefix}b/>");
    }
    if st.italic {
        let _ = write!(out, "<{prefix}i/>");
    }
    if st.strikethrough {
        let _ = write!(out, "<{prefix}strike/>");
    }
    if st.underline {
        if st.accounting_underline {
            let val = if st.double_underline { "doubleAccounting" } else { "singleAccounting" };
            let _ = write!(out, "<{prefix}u val=\"{val}\"/>");
        } else if st.double_underline {
            let _ = write!(out, "<{prefix}u val=\"double\"/>");
        } else {
            let _ = write!(out, "<{prefix}u/>");
        }
    }
    match st.vert_align {
        1 => {
            let _ = write!(out, "<{prefix}vertAlign val=\"superscript\"/>");
        }
        2 => {
            let _ = write!(out, "<{prefix}vertAlign val=\"subscript\"/>");
        }
        _ => {}
    }
    let sz = if st.size >= 1.0 && st.size.is_finite() {
        st.size
    } else {
        11.0
    };
    let _ = write!(out, "<{prefix}sz val=\"{sz}\"/>");
    if let Some(t) = theme.font {
        push_color_tag(out, prefix, "color", None, Some((t.idx, t.tint)), None);
    } else {
        push_color_tag(out, prefix, "color", Some(st.color), None, None);
    }
    let fname = if st.font.is_empty() {
        "Calibri"
    } else {
        st.font.as_str()
    };
    let escaped_font = crate::xml_text::attr(fname);
    let _ = write!(out, "<{prefix}name val=\"{escaped_font}\"/></{prefix}font>");
}

fn format_fill_xml(
    st: &crate::style::CellStyle,
    theme: &crate::style_theme::XfTheme,
    pattern: Option<&crate::style_ext::FillPattern>,
    prefix: &str,
    out: &mut String,
) -> bool {
    use std::fmt::Write as _;
    if let Some(p) = pattern {
        if p.kind.is_empty() || p.kind == "none" {
            return false;
        }
        out.clear();
        let ek = crate::xml_text::attr(&p.kind);
        let has_fg = p.fg.is_some() || p.fg_theme.is_some() || p.fg_indexed.is_some();
        let has_bg = p.bg.is_some() || p.bg_theme.is_some() || p.bg_indexed.is_some();
        if has_fg || has_bg {
            let _ = write!(out, "<{prefix}fill><{prefix}patternFill patternType=\"{ek}\">");
            push_color_tag(out, prefix, "fgColor", p.fg, p.fg_theme, p.fg_indexed);
            push_color_tag(out, prefix, "bgColor", p.bg, p.bg_theme, p.bg_indexed);
            let _ = write!(out, "</{prefix}patternFill></{prefix}fill>");
        } else {
            let _ = write!(out, "<{prefix}fill><{prefix}patternFill patternType=\"{ek}\"/></{prefix}fill>");
        }
        true
    } else if let Some(rgb) = st.fill {
        out.clear();
        let _ = write!(out, "<{prefix}fill><{prefix}patternFill patternType=\"solid\">");
        if let Some(t) = theme.fill {
            push_color_tag(out, prefix, "fgColor", None, Some((t.idx, t.tint)), None);
        } else {
            push_color_tag(out, prefix, "fgColor", Some(rgb), None, None);
        }
        let _ = write!(out, "</{prefix}patternFill></{prefix}fill>");
        true
    } else {
        false
    }
}

fn format_border_xml(
    st: &crate::style::CellStyle,
    diag: Option<&crate::style_ext::DiagBorder>,
    prefix: &str,
    out: &mut String,
) -> bool {
    use std::fmt::Write as _;
    if st.border.iter().all(|b| b.style == 0) && diag.is_none() {
        return false;
    }
    out.clear();
    let _ = write!(out, "<{prefix}border");
    if let Some(d) = diag {
        if d.up {
            out.push_str(" diagonalUp=\"1\"");
        }
        if d.down {
            out.push_str(" diagonalDown=\"1\"");
        }
    }
    out.push('>');
    for (side_name, b) in [
        ("left", &st.border[0]),
        ("right", &st.border[1]),
        ("top", &st.border[2]),
        ("bottom", &st.border[3]),
    ] {
        if b.style == 0 {
            let _ = write!(out, "<{prefix}{side_name}/>");
        } else {
            let sname = crate::style::Border::ooxml_name(b.style);
            let _ = write!(
                out,
                "<{prefix}{side_name} style=\"{sname}\"><{prefix}color rgb=\"FF{:02X}{:02X}{:02X}\"/></{prefix}{side_name}>",
                b.color[0], b.color[1], b.color[2]
            );
        }
    }
    if let Some(d) = diag {
        let dstyle = crate::xml_text::attr(&d.style);
        let _ = write!(out, "<{prefix}diagonal style=\"{dstyle}\">");
        push_color_tag(out, prefix, "color", Some(d.color), d.color_theme, None);
        let _ = write!(out, "</{prefix}diagonal>");
    } else {
        let _ = write!(out, "<{prefix}diagonal/>");
    }
    let _ = write!(out, "</{prefix}border>");
    true
}

#[allow(clippy::too_many_arguments)]
fn format_xf_xml(
    st: &crate::style::CellStyle,
    quote: bool,
    nf_id: u16,
    font_id: u16,
    fill_id: u16,
    border_id: u16,
    prefix: &str,
    out: &mut String,
) {
    use std::fmt::Write as _;
    let has_align = st.halign != 0
        || st.valign != 0
        || st.wrap
        || st.shrink_to_fit
        || st.indent > 0
        || st.vertical_text
        || st.rotation != 0;
    let has_prot = !st.locked || st.hidden;

    out.clear();
    let _ = write!(
        out,
        "<{prefix}xf numFmtId=\"{nf_id}\" fontId=\"{font_id}\" fillId=\"{fill_id}\" borderId=\"{border_id}\" xfId=\"0\""
    );
    if nf_id != 0 {
        out.push_str(" applyNumberFormat=\"1\"");
    }
    if font_id != 0 {
        out.push_str(" applyFont=\"1\"");
    }
    if fill_id != 0 {
        out.push_str(" applyFill=\"1\"");
    }
    if border_id != 0 {
        out.push_str(" applyBorder=\"1\"");
    }
    if has_align {
        out.push_str(" applyAlignment=\"1\"");
    }
    if has_prot {
        out.push_str(" applyProtection=\"1\"");
    }
    if quote {
        out.push_str(" quotePrefix=\"1\"");
    }
    if !has_align && !has_prot {
        out.push_str("/>");
    } else {
        out.push('>');
        if has_align {
            let _ = write!(out, "<{prefix}alignment");
            match st.halign {
                1 => out.push_str(" horizontal=\"left\""),
                2 => out.push_str(" horizontal=\"center\""),
                3 => out.push_str(" horizontal=\"right\""),
                4 => out.push_str(" horizontal=\"centerContinuous\""),
                5 => out.push_str(" horizontal=\"distributed\""),
                _ => {}
            }
            match st.valign {
                1 => out.push_str(" vertical=\"top\""),
                2 => out.push_str(" vertical=\"center\""),
                3 => out.push_str(" vertical=\"bottom\""),
                _ => {}
            }
            if st.wrap {
                out.push_str(" wrapText=\"1\"");
            }
            if st.shrink_to_fit {
                out.push_str(" shrinkToFit=\"1\"");
            }
            if st.indent > 0 {
                let _ = write!(out, " indent=\"{}\"", st.indent);
            }
            if st.vertical_text {
                out.push_str(" textRotation=\"255\"");
            } else if st.rotation != 0 {
                let v = if st.rotation >= 0 {
                    st.rotation as u32
                } else {
                    (90 - st.rotation) as u32
                };
                let _ = write!(out, " textRotation=\"{v}\"");
            }
            out.push_str("/>");
        }
        if has_prot {
            let _ = write!(
                out,
                "<{prefix}protection locked=\"{}\" hidden=\"{}\"/>",
                u8::from(st.locked),
                u8::from(st.hidden)
            );
        }
        let _ = write!(out, "</{prefix}xf>");
    }
}

/// Contiguous XML string interner that stores all unique elements in one pre-sized `String`
/// buffer and indexes them by 64-bit FxHash + byte span (zero per-element `String` allocations).
struct XmlInternPool {
    buf: String,
    spans: Vec<(u32, u32)>,
    index: FxHashMap<u64, u16>,
    overflow: Vec<(u64, u16)>,
}

impl XmlInternPool {
    fn with_capacity(buf_cap: usize, item_cap: usize) -> Self {
        let mut index = FxHashMap::default();
        index.reserve(item_cap);
        Self {
            buf: String::with_capacity(buf_cap),
            spans: Vec::with_capacity(item_cap),
            index,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn hash_str(s: &str) -> u64 {
        let mut h = FxHasher::default();
        h.write(s.as_bytes());
        h.finish()
    }

    #[inline]
    fn len(&self) -> usize {
        self.spans.len()
    }

    fn intern(&mut self, s: &str, limit_err: &str) -> Result<u16> {
        let h = Self::hash_str(s);
        if let Some(&id) = self.index.get(&h) {
            let (a, b) = self.spans[usize::from(id)];
            if &self.buf[a as usize..b as usize] == s {
                return Ok(id);
            }
            for &(oh, oid) in &self.overflow {
                if oh == h {
                    let (oa, ob) = self.spans[usize::from(oid)];
                    if &self.buf[oa as usize..ob as usize] == s {
                        return Ok(oid);
                    }
                }
            }
            let id = u16::try_from(self.spans.len()).context(limit_err.to_owned())?;
            ensure!(id < 65_490, "{limit_err}");
            let start = self.buf.len() as u32;
            self.buf.push_str(s);
            let end = self.buf.len() as u32;
            self.spans.push((start, end));
            self.overflow.push((h, id));
            return Ok(id);
        }
        let id = u16::try_from(self.spans.len()).context(limit_err.to_owned())?;
        ensure!(id < 65_490, "{limit_err}");
        let start = self.buf.len() as u32;
        self.buf.push_str(s);
        let end = self.buf.len() as u32;
        self.spans.push((start, end));
        self.index.insert(h, id);
        Ok(id)
    }
}

fn parse_base_num_fmts(styles_xml: &str) -> std::collections::BTreeMap<u16, String> {
    let mut out = std::collections::BTreeMap::new();
    let trimmed = styles_xml.trim_start_matches('\u{feff}');
    if let Ok(doc) = roxmltree::Document::parse(trimmed) {
        if let Some(nf_node) = doc
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().namespace() == doc.root_element().tag_name().namespace() && n.tag_name().name() == "numFmts")
        {
            for ch in nf_node
                .children()
                .filter(|n| n.is_element() && n.tag_name().namespace() == doc.root_element().tag_name().namespace() && n.tag_name().name() == "numFmt")
            {
                if let (Some(id_s), Some(code)) =
                    (ch.unqualified_attr("numFmtId"), ch.unqualified_attr("formatCode"))
                    && let Ok(id) = id_s.trim().parse::<u16>()
                {
                    out.insert(id, code.to_owned());
                }
            }
        }
        return out;
    }
    // Fallback streaming scan if `xl/styles.xml` contains non-strict markup elsewhere.
    let mut reader = quick_xml::Reader::from_str(trimmed);
    let mut in_num_fmts = false;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) => {
                let local = e.local_name();
                if local.as_ref() == "numFmts" {
                    in_num_fmts = true;
                } else if in_num_fmts && local.as_ref() == "numFmt" {
                    let mut id_opt = None;
                    let mut code_opt = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            "numFmtId" => id_opt = attr.value.trim().parse::<u16>().ok(),
                            "formatCode" => {
                                code_opt = quick_xml::escape::unescape(&attr.value)
                                    .ok()
                                    .map(|c| c.into_owned());
                            }
                            _ => {}
                        }
                    }
                    if let (Some(id), Some(code)) = (id_opt, code_opt) {
                        out.insert(id, code);
                    }
                }
            }
            Ok(quick_xml::events::Event::Empty(e)) => {
                if in_num_fmts && e.local_name().as_ref() == "numFmt" {
                    let mut id_opt = None;
                    let mut code_opt = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            "numFmtId" => id_opt = attr.value.trim().parse::<u16>().ok(),
                            "formatCode" => {
                                code_opt = quick_xml::escape::unescape(&attr.value)
                                    .ok()
                                    .map(|c| c.into_owned());
                            }
                            _ => {}
                        }
                    }
                    if let (Some(id), Some(code)) = (id_opt, code_opt) {
                        out.insert(id, code);
                    }
                }
            }
            Ok(quick_xml::events::Event::End(e)) => {
                if e.local_name().as_ref() == "numFmts" {
                    break;
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn scan_xml_num_fmt_ids(xml: &str, out: &mut std::collections::BTreeSet<u16>) -> bool {
    let mut reader = quick_xml::Reader::from_str(xml.trim_start_matches('\u{feff}'));
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e)) => {
                for attr in e.attributes() {
                    let Ok(attr) = attr else {
                        return false;
                    };
                    let key = attr.key.as_ref();
                    let local = key.rsplit_once(':').map_or(key, |(_, l)| l);
                    if local == "numFmtId"
                        && let Ok(id) = attr.value.trim().parse::<u16>()
                    {
                        out.insert(id);
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) => return true,
            Err(_) => return false,
            _ => {}
        }
    }
}

/// Collect `numFmtId` values referenced by untouched pivot tables, pivot caches,
/// external pivots, and preserved `<dxfs>` so compacting `xl/styles.xml` never
/// breaks or renumbers custom number formats used by passthrough parts.
fn collect_preserved_num_fmt_ids(
    zip: Option<&mut ZipArchive<File>>,
    wb: &Workbook,
    dxfs_xml: &str,
) -> (std::collections::BTreeSet<u16>, bool) {
    let mut referenced = std::collections::BTreeSet::new();
    let mut preserve_all = !scan_xml_num_fmt_ids(dxfs_xml, &mut referenced);

    let Some(z) = zip else {
        return (referenced, preserve_all);
    };

    let mut candidate_parts: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for i in 0..z.len() {
        let Ok(raw) = z.by_index_raw(i) else {
            preserve_all = true;
            continue;
        };
        let Ok(name) = raw.name() else {
            preserve_all = true;
            continue;
        };
        let lower = name.to_ascii_lowercase();
        // Cache records hold only data, can be very large and never carry a `numFmtId`.
        if lower.ends_with(".xml")
            && !lower.contains("/_rels/")
            && lower.contains("pivot")
            && !lower.contains("pivotcacherecords")
        {
            candidate_parts.insert(name.into_owned());
        }
    }
    for pv in &wb.pivots {
        if let Some(p) = pv.imported_part.as_deref() {
            let norm = p.trim_start_matches('/');
            if !norm.is_empty() && z.index_for_name(norm).is_some() {
                candidate_parts.insert(norm.to_owned());
            }
        }
        if let Some(c) = pv.imported_cache.as_deref() {
            let norm = c.trim_start_matches('/');
            if !norm.is_empty() && z.index_for_name(norm).is_some() {
                candidate_parts.insert(norm.to_owned());
            }
        }
    }
    for ep in &wb.external_pivots {
        let norm = ep.part.trim_start_matches('/');
        if !norm.is_empty() && z.index_for_name(norm).is_some() {
            candidate_parts.insert(norm.to_owned());
        }
    }

    for part in candidate_parts {
        match super::read_zip_text(z, &part) {
            Ok(xml) => {
                if !scan_xml_num_fmt_ids(&xml, &mut referenced) {
                    preserve_all = true;
                }
            }
            Err(_) => {
                preserve_all = true;
            }
        }
    }
    (referenced, preserve_all)
}

fn alloc_custom_num_fmt_id(
    next_id: &mut u16,
    used_ids: &mut HashSet<u16>,
) -> Result<u16> {
    let mut cand = (*next_id).max(164);
    loop {
        if !used_ids.contains(&cand) {
            used_ids.insert(cand);
            *next_id = cand.saturating_add(1);
            return Ok(cand);
        }
        if cand == u16::MAX {
            break;
        }
        cand += 1;
    }
    for gap in 164..(*next_id).max(164) {
        if !used_ids.contains(&gap) {
            used_ids.insert(gap);
            return Ok(gap);
        }
    }
    anyhow::bail!("数字格式数量超限")
}

// A style name indexes cellStyleXfs. A cell indexes cellXfs, whose xfId
// points back to cellStyleXfs. Preserve parent styles verbatim and only
// coalesce exact duplicate native cell XFs under the same namespace scope.
struct NamedXfs {
    xml: String,
    indices: Vec<u16>,
}

fn compact_named_xfs(xml: &str) -> Result<Option<NamedXfs>> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let native = |n: roxmltree::Node, local:&str| n.is_element()
        && n.tag_name().namespace()==root.tag_name().namespace() && n.tag_name().name()==local;
    let named = root.children().filter(|n|native(*n,"cellStyles"))
        .flat_map(|n|n.children())
        .any(|n| native(n,"cellStyle") && (n.unqualified_attr("name") != Some("Normal")
            || n.unqualified_attr("xfId") != Some("0")
            || n.attributes().any(|a| a.namespace().is_some() || !matches!(a.name(),"name"|"xfId"|"builtinId"))
            || n.children().any(|k|k.is_element())));
    let bases = root.children().filter(|n|native(*n,"cellStyleXfs"))
        .flat_map(|n|n.children()).filter(|n|native(*n,"xf")).take(2).count();
    if !named && bases <= 1 { return Ok(None); }
    let mut tables = root.children().filter(|n| native(*n,"cellXfs"));
    let xfs = tables.next().context("原件含有命名样式但缺少单元格格式表，无法清理")?;
    ensure!(tables.next().is_none(),"命名样式的格式表不唯一，无法清理");
    let mut edits = Vec::new();
    let mut seen = HashMap::new();
    let mut indices = Vec::new();
    let mut count = 0usize;
    for xf in xfs.children().filter(|n| native(*n, "xf")) {
        let raw = &xml[xf.range()];
        if let Some(&first) = seen.get(raw) {
            indices.push(first);
            edits.push((xf.range(), String::new()));
        } else {
            let next = u16::try_from(count).context("原件样式数量过多")?;
            indices.push(next);
            seen.insert(raw, next);
            count += 1;
        }
    }
    ensure!(count > 0, "命名样式无对应的单元格格式");
    if let Some(attr) = xfs.unqualified_attr_node("count")
        && attr.value().parse::<usize>().ok() != Some(count)
    {
        edits.push((attr.range_value(), count.to_string()));
    }
    Ok(Some(NamedXfs {
        xml: crate::xml_scope::edited_fragment(xml, 0..xml.len(), edits)?,
        indices,
    }))
}

fn mapped_xf(mapping: Option<&[u16]>, old: u16) -> Result<u16> {
    match mapping {
        None => Ok(old),
        Some(m) => m
            .get(usize::from(old))
            .copied()
            .context("单元格格式索引超出原表，无法清理"),
    }
}

fn map_column_xfs(xml:&str, name:&str, mapping:&[u16]) -> Result<String> {
    if !xml.contains("style") { return Ok(xml.to_owned()); }
    let closed=format!("{xml}</{name}>");
    let doc=roxmltree::Document::parse(&closed)?;
    let root=doc.root_element();
    let native = |n: roxmltree::Node, local:&str| n.is_element()
        && n.tag_name().namespace()==root.tag_name().namespace() && n.tag_name().name()==local;
    let mut edits = Vec::new();
    for col in root
        .children()
        .filter(|n| native(*n, "cols"))
        .flat_map(|n| n.children())
        .filter(|n| native(*n, "col"))
    {
        if let Some(attr) = col.unqualified_attr_node("style") {
            let old = attr.value().parse::<u16>().context("列样式编号无效")?;
            let next = mapped_xf(Some(mapping), old)?;
            if old != next {
                edits.push((attr.range_value(), next.to_string()));
            }
        }
    }
    crate::xml_scope::edited_fragment(xml, 0..xml.len(), edits)
}

struct FreshStyles {
    sid_to_xf: Vec<Option<u16>>,
    xml: Vec<u8>,
    sig: (u32, u64),
    saved: super::delta::SavedStyles,
}

impl FreshStyles {
    fn build(
        mut zip: Option<&mut ZipArchive<File>>,
        wb: &Workbook,
        ordered_sheets: &[(&str, &Sheet)],
    ) -> Result<Self> {
        let existing_styles = zip
            .as_deref_mut()
            .filter(|z| z.index_for_name(STYLES_PART).is_some())
            .and_then(|z| super::read_zip_text(z, STYLES_PART).ok());
        Self::build_from_template(zip, wb, ordered_sheets, existing_styles)
    }

    fn build_from_template(
        mut zip: Option<&mut ZipArchive<File>>,
        wb: &Workbook,
        ordered_sheets: &[(&str, &Sheet)],
        existing_styles: Option<String>,
    ) -> Result<Self> {
        use std::fmt::Write as _;
        let default_style = crate::style::CellStyle::default_dark();
        let style_count = wb.styles.len();
        let mut used = vec![false; style_count.max(1)];
        used[0] = true;
        for &(_, sheet) in ordered_sheets {
            if !sheet.styles.is_empty() {
                for (_, &sid) in sheet.styles.iter() {
                    if let Some(slot) = used.get_mut(usize::from(sid)) {
                        *slot = true;
                    }
                }
            }
            for sid in sheet.row_styles.span_style_ids() {
                if let Some(slot) = used.get_mut(usize::from(sid)) {
                    *slot = true;
                }
            }
            for sid in sheet.col_styles.span_style_ids() {
                if let Some(slot) = used.get_mut(usize::from(sid)) {
                    *slot = true;
                }
            }
        }

        let dxfs_xml = existing_styles
            .as_deref()
            .and_then(extract_dxfs_slice)
            .unwrap_or("<dxfs count=\"0\"/>");
        let table_styles_xml = existing_styles
            .as_deref()
            .and_then(|s| extract_top_level_style_section(s, "tableStyles"))
            .unwrap_or("<tableStyles count=\"0\" defaultTableStyle=\"TableStyleMedium2\" defaultPivotStyle=\"PivotStyleLight16\"/>");
        let colors_xml = existing_styles
            .as_deref()
            .and_then(|s| extract_top_level_style_section(s, "colors"))
            .unwrap_or("");
        let ext_lst_xml = existing_styles
            .as_deref()
            .and_then(|s| extract_top_level_style_section(s, "extLst"))
            .unwrap_or("");

        let active_count = used.iter().filter(|&&u| u).count();
        let mut num_fmts_xml = String::new();
        let mut num_fmt_count = 0usize;
        let mut preserved_num_fmts: Vec<(u16, String)> = Vec::new();
        let mut used_num_fmt_ids: HashSet<u16> = HashSet::new();
        let mut next_num_fmt_id: u16 = 164;

        if let Some(styles_xml) = existing_styles.as_deref() {
            let base_num_fmts = parse_base_num_fmts(styles_xml);
            if !base_num_fmts.is_empty() {
                let (referenced_ids, preserve_all) =
                    collect_preserved_num_fmt_ids(zip.as_deref_mut(), wb, dxfs_xml);
                for (id, code) in base_num_fmts {
                    if preserve_all || referenced_ids.contains(&id) {
                        let escaped = crate::xml_text::attr(&code);
                        let _ = write!(
                            num_fmts_xml,
                            "<numFmt numFmtId=\"{id}\" formatCode=\"{escaped}\"/>"
                        );
                        num_fmt_count += 1;
                        used_num_fmt_ids.insert(id);
                        if id >= next_num_fmt_id {
                            next_num_fmt_id = id.saturating_add(1);
                        }
                        preserved_num_fmts.push((id, code));
                    }
                }
            }
        }

        let mut num_fmt_map: FxHashMap<&str, u16> = FxHashMap::default();
        for (id, code) in &preserved_num_fmts {
            if !code.is_empty() && code != "General" && code != "@" {
                num_fmt_map.entry(code.as_str()).or_insert(*id);
            }
        }

        let mut fonts = XmlInternPool::with_capacity(512, active_count.min(64).max(8));
        fonts.intern(
            "<font><sz val=\"11\"/><color rgb=\"FF000000\"/><name val=\"Calibri\"/></font>",
            "字体数量超限",
        )?;

        let mut fills = XmlInternPool::with_capacity(active_count.min(4096) * 84 + 128, active_count.min(4096).max(8));
        fills.intern("<fill><patternFill patternType=\"none\"/></fill>", "填充数量超限")?;
        fills.intern("<fill><patternFill patternType=\"gray125\"/></fill>", "填充数量超限")?;

        let mut borders = XmlInternPool::with_capacity(256, active_count.min(64).max(8));
        borders.intern(
            "<border><left/><right/><top/><bottom/><diagonal/></border>",
            "边框数量超限",
        )?;

        let mut cell_xfs_xml = String::with_capacity(active_count * 96);
        let mut cell_xfs_count = 0usize;
        let mut sid_to_xf: Vec<Option<u16>> = vec![None; style_count.max(1)];
        let mut xf_to_sid: HashMap<u16, u16> = HashMap::with_capacity(active_count);

        let mut scratch = String::with_capacity(256);

        for (sid_idx, &is_used) in used.iter().enumerate() {
            if !is_used {
                continue;
            }
            let sid = u16::try_from(sid_idx).context("样式索引溢出")?;
            let st = style_ref(wb, sid, &default_style);
            let theme = wb.styles.theme_of(sid);

            // 1. Number format
            let nf_id: u16 = if st.format.is_empty() || st.format == "General" {
                0
            } else if st.format == "@" {
                49
            } else if let Some(&id) = num_fmt_map.get(st.format.as_str()) {
                id
            } else {
                let id = alloc_custom_num_fmt_id(&mut next_num_fmt_id, &mut used_num_fmt_ids)?;
                num_fmt_map.insert(st.format.as_str(), id);
                let escaped = crate::xml_text::attr(&st.format);
                let _ = write!(
                    num_fmts_xml,
                    "<numFmt numFmtId=\"{id}\" formatCode=\"{escaped}\"/>"
                );
                num_fmt_count += 1;
                id
            };

            // 2. Font
            format_font_xml(st, &theme, "", &mut scratch);
            let font_id = fonts.intern(&scratch, "字体数量超限")?;

            // 3. Fill
            let eff_pat = wb.styles.effective_pattern_of(sid);
            let fill_id = if format_fill_xml(st, &theme, eff_pat.as_deref(), "", &mut scratch) {
                fills.intern(&scratch, "填充数量超限")?
            } else {
                0
            };

            // 4. Border
            let border_id = if format_border_xml(st, wb.styles.diag_of(sid), "", &mut scratch) {
                borders.intern(&scratch, "边框数量超限")?
            } else {
                0
            };

            // 5. XF
            format_xf_xml(
                st,
                wb.styles.quote_of(sid),
                nf_id,
                font_id,
                fill_id,
                border_id,
                "",
                &mut scratch,
            );

            let xf = u16::try_from(cell_xfs_count).context("单元格样式数量超限")?;
            ensure!(xf < 65_490, "单元格样式数量超限");
            cell_xfs_xml.push_str(&scratch);
            cell_xfs_count += 1;
            sid_to_xf[sid_idx] = Some(xf);
            xf_to_sid.insert(xf, sid);
        }

        let est = 512
            + num_fmts_xml.len()
            + fonts.buf.len()
            + fills.buf.len()
            + borders.buf.len()
            + cell_xfs_xml.len()
            + dxfs_xml.len();
        let mut xml = String::with_capacity(est);
        xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"");
        if let Some(original) = existing_styles.as_deref() {
            xml.push_str(&style_root_namespace_attrs(original));
        }
        xml.push('>');
        if num_fmt_count > 0 {
            let _ = write!(xml, "<numFmts count=\"{num_fmt_count}\">");
            xml.push_str(&num_fmts_xml);
            xml.push_str("</numFmts>");
        }
        let _ = write!(xml, "<fonts count=\"{}\">", fonts.len());
        xml.push_str(&fonts.buf);
        xml.push_str("</fonts>");
        let _ = write!(xml, "<fills count=\"{}\">", fills.len());
        xml.push_str(&fills.buf);
        xml.push_str("</fills>");
        let _ = write!(xml, "<borders count=\"{}\">", borders.len());
        xml.push_str(&borders.buf);
        xml.push_str("</borders>");
        xml.push_str("<cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>");
        let _ = write!(xml, "<cellXfs count=\"{cell_xfs_count}\">");
        xml.push_str(&cell_xfs_xml);
        xml.push_str("</cellXfs>");
        xml.push_str("<cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles>");
        xml.push_str(dxfs_xml);
        xml.push_str(table_styles_xml);
        xml.push_str(colors_xml);
        xml.push_str(ext_lst_xml);
        xml.push_str("</styleSheet>");
        if existing_styles.is_some() {
            // Copied sections come from the source file. Never publish a part Excel cannot parse.
            roxmltree::Document::parse(&xml).context("重建样式表失败，原文件的样式扩展无法保留")?;
        }

        let bytes = xml.into_bytes();
        let mut crc = flate2::Crc::new();
        crc.update(&bytes);
        let sig = (crc.sum(), bytes.len() as u64);
        let saved = super::delta::SavedStyles::from_direct(sig, &xf_to_sid, &wb.styles);
        Ok(Self {
            sid_to_xf,
            xml: bytes,
            sig,
            saved,
        })
    }
}

struct StyleSection {
    tag_name: String,
    existing: usize,
    existing_ranges: Vec<Range<usize>>,
    count_range: Option<Range<usize>>,
    open_end_gt: usize,
    close_start: usize,
    is_empty_tag: bool,
    present: bool,
    insert_if_missing: usize,
    added: Vec<String>,
    lookup: Option<FxHashMap<String, u16>>,
}

impl StyleSection {
    fn intern(&mut self, original: &str, item: &str, limit_err: &str) -> Result<u16> {
        if let Some(lookup) = self.lookup.as_mut() {
            if let Some(&id) = lookup.get(item) {
                return Ok(id);
            }
            let id = u16::try_from(self.existing + self.added.len()).context(limit_err.to_owned())?;
            ensure!(id < 65_490, "{limit_err}");
            let owned = item.to_owned();
            lookup.insert(owned.clone(), id);
            self.added.push(owned);
            return Ok(id);
        }
        if self.added.len() < 3 {
            for (j, prev) in self.added.iter().enumerate() {
                if prev == item {
                    return u16::try_from(self.existing + j).context(limit_err.to_owned());
                }
            }
            let item_len = item.len();
            for (i, r) in self.existing_ranges.iter().enumerate() {
                if r.len() == item_len && &original[r.clone()] == item {
                    return u16::try_from(i).context(limit_err.to_owned());
                }
            }
            let id = u16::try_from(self.existing + self.added.len()).context(limit_err.to_owned())?;
            ensure!(id < 65_490, "{limit_err}");
            self.added.push(item.to_owned());
            return Ok(id);
        }
        let mut map = FxHashMap::default();
        map.reserve(self.existing_ranges.len() + self.added.len() + 8);
        for (i, r) in self.existing_ranges.iter().enumerate() {
            if let Ok(idx) = u16::try_from(i) {
                map.entry(original[r.clone()].to_owned()).or_insert(idx);
            }
        }
        for (j, prev) in self.added.iter().enumerate() {
            if let Ok(idx) = u16::try_from(self.existing + j) {
                map.entry(prev.clone()).or_insert(idx);
            }
        }
        if let Some(&id) = map.get(item) {
            self.lookup = Some(map);
            return Ok(id);
        }
        let id = u16::try_from(self.existing + self.added.len()).context(limit_err.to_owned())?;
        ensure!(id < 65_490, "{limit_err}");
        let owned = item.to_owned();
        map.insert(owned.clone(), id);
        self.lookup = Some(map);
        self.added.push(owned);
        Ok(id)
    }

    fn collect_edits(&self, edits: &mut Vec<(Range<usize>, String)>) {
        if self.added.is_empty() {
            return;
        }
        let total = self.existing + self.added.len();
        let body = self.added.concat();
        if !self.present {
            edits.push((
                self.insert_if_missing..self.insert_if_missing,
                format!(
                    "<{} count=\"{total}\">{body}</{}>",
                    self.tag_name, self.tag_name
                ),
            ));
        } else if self.is_empty_tag {
            if let Some(cr) = &self.count_range {
                edits.push((cr.clone(), total.to_string()));
                edits.push((
                    self.close_start..self.close_start + 2,
                    format!(">{body}</{}>", self.tag_name),
                ));
            } else {
                edits.push((
                    self.close_start..self.close_start + 2,
                    format!(" count=\"{total}\">{body}</{}>", self.tag_name),
                ));
            }
        } else {
            if let Some(cr) = &self.count_range {
                edits.push((cr.clone(), total.to_string()));
            } else {
                edits.push((self.open_end_gt..self.open_end_gt, format!(" count=\"{total}\"")));
            }
            edits.push((self.close_start..self.close_start, body));
        }
    }
}

/// Appends new styles into an existing `xl/styles.xml` while keeping every
/// existing `0..N-1` XF, `<dxfs>`, `<tableStyles>`, `<colors>`, `<extLst>`,
/// and namespace prefix byte-for-byte intact.
struct StyleAppender {
    original: String,
    prefix: String,
    num_fmts: StyleSection,
    num_fmt_map: HashMap<String, u16>,
    next_num_fmt_id: u16,
    fonts: StyleSection,
    fills: StyleSection,
    borders: StyleSection,
    cell_xfs: StyleSection,
    sid_cache: HashMap<u16, u16>,
    scratch: String,
}

impl StyleAppender {
    fn new(original: String) -> Result<Self> {
        let doc = roxmltree::Document::parse(&original).context("解析原样式表失败")?;
        let root = doc.root_element();
        ensure!(root.tag_name().name() == "styleSheet", "样式表根节点无效");
        let root_start = root.range().start;
        let root_open_end = {
            let mut r = quick_xml::Reader::from_str(&original[root_start..]);
            r.read_event()?;
            root_start + r.buffer_position() as usize
        };
        let root_open = &original[root_start..root_open_end];
        let root_qname = root_open
            .strip_prefix('<')
            .unwrap_or("")
            .split(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            .next()
            .unwrap_or("styleSheet");
        let prefix = root_qname
            .split_once(':')
            .map(|(p, _)| format!("{p}:"))
            .unwrap_or_default();
        let root_close_pos = original
            .rfind(&format!("</{root_qname}>"))
            .unwrap_or(original.len());

        let inspect_section = |local: &str,
                               child_local: &str,
                               insert_pos: usize|
         -> Result<StyleSection> {
            let tag_name = format!("{prefix}{local}");
            let Some(node) = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == local)
            else {
                return Ok(StyleSection {
                    tag_name,
                    existing: 0,
                    existing_ranges: Vec::new(),
                    count_range: None,
                    open_end_gt: insert_pos,
                    close_start: insert_pos,
                    is_empty_tag: false,
                    present: false,
                    insert_if_missing: insert_pos,
                    added: Vec::new(),
                    lookup: None,
                });
            };
            let range = node.range();
            let raw = &original[range.clone()];
            let mut r = quick_xml::Reader::from_str(raw);
            let ev = r.read_event()?;
            let open_len = r.buffer_position() as usize;
            let is_empty_tag = matches!(ev, quick_xml::events::Event::Empty(_));
            let count_range = node.unqualified_attr_node("count").map(|a| a.range_value());
            let (open_end_gt, close_start) = if is_empty_tag {
                let slash = range.start + open_len - 2;
                (slash, slash)
            } else {
                let gt = range.start + open_len - 1;
                let close_tag_start = raw
                    .rfind("</")
                    .map(|p| range.start + p)
                    .context("样式容器缺少闭合标签")?;
                (gt, close_tag_start)
            };
            let mut existing = 0usize;
            let mut existing_ranges = Vec::new();
            for ch in node
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == child_local)
            {
                existing_ranges.push(ch.range());
                existing += 1;
            }
            let actual_tag_name = raw
                .strip_prefix('<')
                .unwrap_or(&tag_name)
                .split(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                .next()
                .unwrap_or(&tag_name)
                .to_owned();
            Ok(StyleSection {
                tag_name: actual_tag_name,
                existing,
                existing_ranges,
                count_range,
                open_end_gt,
                close_start,
                is_empty_tag,
                present: true,
                insert_if_missing: range.start,
                added: Vec::new(),
                lookup: None,
            })
        };

        let find_before = |after_names: &[&str]| -> usize {
            root.children()
                .filter(|n| n.is_element())
                .find(|n| after_names.contains(&n.tag_name().name()))
                .map(|n| n.range().start)
                .unwrap_or(root_close_pos)
        };

        let num_fmts_pos = find_before(&[
            "fonts",
            "fills",
            "borders",
            "cellStyleXfs",
            "cellXfs",
            "cellStyles",
            "dxfs",
            "tableStyles",
            "colors",
            "extLst",
        ]);
        let fonts_pos = find_before(&[
            "fills",
            "borders",
            "cellStyleXfs",
            "cellXfs",
            "cellStyles",
            "dxfs",
            "tableStyles",
            "colors",
            "extLst",
        ]);
        let fills_pos = find_before(&[
            "borders",
            "cellStyleXfs",
            "cellXfs",
            "cellStyles",
            "dxfs",
            "tableStyles",
            "colors",
            "extLst",
        ]);
        let borders_pos = find_before(&[
            "cellStyleXfs",
            "cellXfs",
            "cellStyles",
            "dxfs",
            "tableStyles",
            "colors",
            "extLst",
        ]);
        let xfs_pos = find_before(&["cellStyles", "dxfs", "tableStyles", "colors", "extLst"]);

        let num_fmts = inspect_section("numFmts", "numFmt", num_fmts_pos)?;
        let fonts = inspect_section("fonts", "font", fonts_pos)?;
        let fills = inspect_section("fills", "fill", fills_pos)?;
        let borders = inspect_section("borders", "border", borders_pos)?;
        let cell_xfs = inspect_section("cellXfs", "xf", xfs_pos)?;

        let mut num_fmt_map = HashMap::new();
        // Include existing users even when the original definition is absent.
        // Already parsed here, no second XML tree or read of the source.
        let mut next_num_fmt_id: u16 = 164;
        for node in root.descendants().filter(|n| n.is_element()) {
            if let Some(id) = node.unqualified_attr("numFmtId")
                && let Ok(value) = id.trim().parse::<u16>()
            {
                next_num_fmt_id = next_num_fmt_id.max(value.saturating_add(1));
            }
        }
        if let Some(nf_node) = root
            .children()
            .find(|n| n.is_element() && n.tag_name().namespace() == root.tag_name().namespace() && n.tag_name().name() == "numFmts")
        {
            for ch in nf_node
                .children()
                .filter(|n| n.is_element() && n.tag_name().namespace() == root.tag_name().namespace() && n.tag_name().name() == "numFmt")
            {
                if let (Some(id_s), Some(code)) =
                    (ch.unqualified_attr("numFmtId"), ch.unqualified_attr("formatCode"))
                    && let Ok(id) = id_s.trim().parse::<u16>()
                {
                    num_fmt_map.entry(code.to_owned()).or_insert(id);
                }
            }
        }

        Ok(Self {
            original,
            prefix,
            num_fmts,
            num_fmt_map,
            next_num_fmt_id,
            fonts,
            fills,
            borders,
            cell_xfs,
            sid_cache: HashMap::new(),
            scratch: String::with_capacity(256),
        })
    }

    fn intern_style(&mut self, wb: &Workbook, sid: u16) -> Result<u16> {
        if let Some(&xf) = self.sid_cache.get(&sid) {
            return Ok(xf);
        }
        let default_style = crate::style::CellStyle::default_dark();
        let st = style_ref(wb, sid, &default_style);
        let theme = wb.styles.theme_of(sid);

        // 1. Number format
        let nf_id: u16 = if st.format.is_empty() || st.format == "General" {
            0
        } else if st.format == "@" {
            49
        } else if let Some(&id) = self.num_fmt_map.get(&st.format) {
            id
        } else {
            let id = self.next_num_fmt_id;
            ensure!(id < u16::MAX, "数字格式数量超限");
            self.next_num_fmt_id = id + 1;
            self.num_fmt_map.insert(st.format.clone(), id);
            let escaped = crate::xml_text::attr(&st.format);
            self.num_fmts.added.push(format!(
                "<{}numFmt numFmtId=\"{id}\" formatCode=\"{escaped}\"/>",
                self.prefix
            ));
            id
        };

        // 2. Font
        format_font_xml(st, &theme, &self.prefix, &mut self.scratch);
        let font_id = self
            .fonts
            .intern(&self.original, &self.scratch, "字体数量超限")?;

        // 3. Fill
        let eff_pat = wb.styles.effective_pattern_of(sid);
        let fill_id = if format_fill_xml(
            st,
            &theme,
            eff_pat.as_deref(),
            &self.prefix,
            &mut self.scratch,
        ) {
            self.fills
                .intern(&self.original, &self.scratch, "填充数量超限")?
        } else {
            0
        };

        // 4. Border
        let border_id = if format_border_xml(
            st,
            wb.styles.diag_of(sid),
            &self.prefix,
            &mut self.scratch,
        ) {
            self.borders
                .intern(&self.original, &self.scratch, "边框数量超限")?
        } else {
            0
        };

        // 5. XF
        format_xf_xml(
            st,
            wb.styles.quote_of(sid),
            nf_id,
            font_id,
            fill_id,
            border_id,
            &self.prefix,
            &mut self.scratch,
        );
        let xf = self
            .cell_xfs
            .intern(&self.original, &self.scratch, "单元格样式数量超限")?;
        self.sid_cache.insert(sid, xf);
        Ok(xf)
    }

    fn finish_with_additions(self) -> Option<(Vec<u8>, HashMap<u16, u16>)> {
        let mut edits: Vec<(Range<usize>, String)> = Vec::new();
        self.num_fmts.collect_edits(&mut edits);
        self.fonts.collect_edits(&mut edits);
        self.fills.collect_edits(&mut edits);
        self.borders.collect_edits(&mut edits);
        self.cell_xfs.collect_edits(&mut edits);
        if edits.is_empty() {
            return None;
        }
        edits.sort_by_key(|(r, _)| (r.start, r.end));
        let extra: usize = edits.iter().map(|(_, s)| s.len()).sum();
        let mut out = String::with_capacity(self.original.len() + extra);
        let mut last = 0usize;
        for (r, s) in edits {
            out.push_str(&self.original[last..r.start]);
            out.push_str(&s);
            last = r.end;
        }
        out.push_str(&self.original[last..]);
        Some((out.into_bytes(), self.sid_cache))
    }
}

#[derive(Clone, Copy, Debug)]
struct SharedRun {
    r_start: u32,
    r_end: u32,
    si: u32,
}

#[derive(Clone, Copy, Debug)]
enum SharedCell {
    Master { r_end: u32, si: u32 },
    Child { si: u32 },
}

/// Compact per-column run plan for OOXML `<f t="shared" ...>` compression on fresh save.
/// Memory usage is O(number of contiguous formula runs), not O(number of cells).
struct SharedFormulaPlan {
    by_col: HashMap<u32, Vec<SharedRun>>,
}

impl SharedFormulaPlan {
    fn build(sheet: &Sheet, arrays: &HashMap<CellRef, (u32, u32, u32, u32)>) -> Option<Self> {
        if !sheet.has_formulas() {
            return None;
        }
        let mut by_col_cells: HashMap<u32, Vec<(u32, crate::store::FormulaRef<'_>)>> =
            HashMap::new();
        for (key, cell) in sheet.formula_cells() {
            if !arrays.is_empty() && arrays.contains_key(&key) {
                continue;
            }
            if !sheet.spill_shapes.is_empty() && sheet.spill_shapes.contains_key(&key) {
                continue;
            }
            if !sheet.declared_dynamic_formulas.is_empty()
                && sheet.declared_dynamic_formulas.contains(&key)
            {
                continue;
            }
            if let Some(fr) = cell.formula_ref() {
                let raw_check: &str = match fr {
                    crate::store::FormulaRef::Arc(a) => a.as_ref(),
                    crate::store::FormulaRef::Shared { template, .. } => {
                        template.master_arc().as_ref()
                    }
                };
                if raw_check.as_bytes().contains(&b'[')
                    || crate::formula::is_table_formula(raw_check)
                    || formula_ref_needs_dynamic_meta(fr)
                {
                    continue;
                }
                by_col_cells.entry(key.col).or_default().push((key.row, fr));
            }
        }
        if by_col_cells.is_empty() {
            return None;
        }
        let mut cols: Vec<u32> = by_col_cells.keys().copied().collect();
        cols.sort_unstable();
        let mut by_col: HashMap<u32, Vec<SharedRun>> = HashMap::new();
        let mut next_si = 0u32;
        let mut prev_key = Vec::with_capacity(128);
        let mut cur_key = Vec::with_capacity(128);
        let mut render_buf = String::with_capacity(128);

        for col in cols {
            let Some(mut cells) = by_col_cells.remove(&col) else {
                continue;
            };
            if cells.len() < 2 {
                continue;
            }
            cells.sort_unstable_by_key(|(r, _)| *r);
            let mut runs = Vec::new();
            let mut run_start = 0u32;
            let mut run_end = 0u32;
            let mut run_active = false;
            let mut prev_shared: Option<(usize, i32, i32)> = None;
            prev_key.clear();

            for (row, fr) in cells {
                // O(1) zero-render continuation when consecutive rows belong to the same
                // in-bounds SharedFormulaTemplate run (even across 256-row page boundaries!).
                if let crate::store::FormulaRef::Shared { template, dr, dc } = fr
                    && run_active
                    && row == run_end.saturating_add(1)
                    && prev_shared
                        == Some((
                            template as *const crate::refs::SharedFormulaTemplate as usize,
                            dr.wrapping_sub(1),
                            dc,
                        ))
                    && template.in_bounds(i64::from(dr), i64::from(dc))
                {
                    run_end = row;
                    prev_shared = Some((
                        template as *const crate::refs::SharedFormulaTemplate as usize,
                        dr,
                        dc,
                    ));
                    continue;
                }
                let f_str: &str = match fr {
                    crate::store::FormulaRef::Arc(a) => a.as_ref(),
                    crate::store::FormulaRef::Shared { template, dr, dc } => {
                        template.render_into(i64::from(dr), i64::from(dc), &mut render_buf);
                        render_buf.as_str()
                    }
                };
                let ok = crate::formula::compiled::encode_relative_formula_key(
                    f_str,
                    row,
                    col,
                    &mut cur_key,
                )
                .is_some();
                let next_shared = match fr {
                    crate::store::FormulaRef::Shared { template, dr, dc }
                        if ok && template.in_bounds(i64::from(dr), i64::from(dc)) =>
                    {
                        Some((
                            template as *const crate::refs::SharedFormulaTemplate as usize,
                            dr,
                            dc,
                        ))
                    }
                    _ => None,
                };
                if ok && run_active && row == run_end.saturating_add(1) && cur_key == prev_key {
                    run_end = row;
                    prev_shared = next_shared;
                } else {
                    if run_active && run_end > run_start {
                        runs.push(SharedRun {
                            r_start: run_start,
                            r_end: run_end,
                            si: next_si,
                        });
                        next_si += 1;
                    }
                    if ok {
                        run_start = row;
                        run_end = row;
                        run_active = true;
                        prev_shared = next_shared;
                        std::mem::swap(&mut prev_key, &mut cur_key);
                    } else {
                        run_active = false;
                        prev_shared = None;
                    }
                }
            }
            if run_active && run_end > run_start {
                runs.push(SharedRun {
                    r_start: run_start,
                    r_end: run_end,
                    si: next_si,
                });
                next_si += 1;
            }
            if !runs.is_empty() {
                by_col.insert(col, runs);
            }
        }
        (!by_col.is_empty()).then_some(Self { by_col })
    }

    #[inline]
    fn lookup(&self, key: CellRef) -> Option<SharedCell> {
        let runs = self.by_col.get(&key.col)?;
        let idx = runs.partition_point(|r| r.r_end < key.row);
        let run = runs.get(idx)?;
        if key.row < run.r_start || key.row > run.r_end {
            return None;
        }
        if key.row == run.r_start {
            Some(SharedCell::Master {
                r_end: run.r_end,
                si: run.si,
            })
        } else {
            Some(SharedCell::Child { si: run.si })
        }
    }
}

#[inline]
fn push_scalar_formula_tag_ref(
    buf: &mut Vec<u8>,
    key: CellRef,
    formula_ref: crate::store::FormulaRef<'_>,
    shared_cell: Option<SharedCell>,
    formula_names: &crate::FormulaNames,
) {
    match shared_cell {
        Some(SharedCell::Master { r_end, si }) => {
            buf.extend_from_slice(b"<f t=\"shared\" ref=\"");
            push_a1(buf, key.row, key.col);
            buf.push(b':');
            push_a1(buf, r_end, key.col);
            buf.extend_from_slice(b"\" si=\"");
            push_u32(buf, si);
            buf.extend_from_slice(b"\">");
            let f_cow = formula_ref.as_cow();
            push_formula_xml_bytes(buf, f_cow.as_ref(), formula_names);
            buf.extend_from_slice(b"</f>");
        }
        Some(SharedCell::Child { si }) => {
            buf.extend_from_slice(b"<f t=\"shared\" si=\"");
            push_u32(buf, si);
            buf.extend_from_slice(b"\"/>");
        }
        None => {
            buf.extend_from_slice(b"<f>");
            let f_cow = formula_ref.as_cow();
            push_formula_xml_bytes(buf, f_cow.as_ref(), formula_names);
            buf.extend_from_slice(b"</f>");
        }
    }
}

#[inline]
fn push_scalar_formula_tag_resolved(
    buf: &mut Vec<u8>,
    key: CellRef,
    f_raw: &str,
    shared_cell: Option<SharedCell>,
    formula_names: &crate::FormulaNames,
) {
    match shared_cell {
        Some(SharedCell::Master { r_end, si }) => {
            buf.extend_from_slice(b"<f t=\"shared\" ref=\"");
            push_a1(buf, key.row, key.col);
            buf.push(b':');
            push_a1(buf, r_end, key.col);
            buf.extend_from_slice(b"\" si=\"");
            push_u32(buf, si);
            buf.extend_from_slice(b"\">");
            push_formula_xml_bytes(buf, f_raw, formula_names);
            buf.extend_from_slice(b"</f>");
        }
        Some(SharedCell::Child { si }) => {
            buf.extend_from_slice(b"<f t=\"shared\" si=\"");
            push_u32(buf, si);
            buf.extend_from_slice(b"\"/>");
        }
        None => {
            buf.extend_from_slice(b"<f>");
            push_formula_xml_bytes(buf, f_raw, formula_names);
            buf.extend_from_slice(b"</f>");
        }
    }
}

fn push_formula_xml_bytes(buf: &mut Vec<u8>, raw: &str, formula_names: &crate::FormulaNames) {
    let formula =
        crate::add_fn_prefixes_with_names_cow(raw.strip_prefix('=').unwrap_or(raw), formula_names);
    crate::xml_text::push_text_keep_quotes(buf, &formula);
}

#[allow(clippy::too_many_arguments)]
fn write_value_buf(
    buf: &mut Vec<u8>,
    sheet: &Sheet,
    arrays: &HashMap<CellRef, (u32, u32, u32, u32)>,
    sst: Option<SheetSstLookup<'_>>,
    key: CellRef,
    cell: crate::store::CellView<'_>,
    xf: Option<u16>,
    prefix: &str,
    cm_index: Option<u32>,
    shared: Option<&SharedFormulaPlan>,
    formula_names: &crate::FormulaNames,
    source_formula: Option<&str>,
) -> Result<()> {
    let runs = if sheet.rich.is_empty() {
        None
    } else {
        sheet.rich.get(&(key.row, key.col)).map(Vec::as_slice)
    };
    let has_valid_runs = match (runs, &cell) {
        (Some(r), _) if !r.is_empty() && !cell.has_formula() => {
            let text_opt = match &cell {
                crate::store::CellView::Value(Value::Text(s))
                | crate::store::CellView::Cell(Cell {
                    value: Value::Text(s),
                    ..
                }) => Some(s.as_ref()),
                _ => None,
            };
            text_opt.is_some_and(|t| r.iter().flat_map(|run| run.text.bytes()).eq(t.bytes()))
        }
        _ => false,
    };

    // Zero-allocation fast path for ordinary unprefixed scalar cells.
    if prefix.is_empty()
        && !cell.has_formula()
        && !has_valid_runs
        && (sheet.spill_shapes.is_empty() || !sheet.spill_shapes.contains_key(&key))
    {
        match cell {
            crate::store::CellView::Number(n) => {
                buf.extend_from_slice(b"<c r=\"");
                push_a1(buf, key.row, key.col);
                if let Some(xf) = xf {
                    buf.extend_from_slice(b"\" s=\"");
                    push_u16(buf, xf);
                }
                if n.is_finite() {
                    buf.extend_from_slice(b"\"><v>");
                    push_f64_xml(buf, n);
                    buf.extend_from_slice(b"</v></c>");
                } else {
                    buf.extend_from_slice(b"\" t=\"e\"><v>#NUM!</v></c>");
                }
                return Ok(());
            }
            crate::store::CellView::Value(val)
            | crate::store::CellView::Cell(Cell { value: val, .. }) => match val {
                Value::Empty => {
                    if let Some(xf) = xf {
                        buf.extend_from_slice(b"<c r=\"");
                        push_a1(buf, key.row, key.col);
                        buf.extend_from_slice(b"\" s=\"");
                        push_u16(buf, xf);
                        buf.extend_from_slice(b"\"/>");
                    }
                    return Ok(());
                }
                Value::Number(n) => {
                    buf.extend_from_slice(b"<c r=\"");
                    push_a1(buf, key.row, key.col);
                    if let Some(xf) = xf {
                        buf.extend_from_slice(b"\" s=\"");
                        push_u16(buf, xf);
                    }
                    if n.is_finite() {
                        buf.extend_from_slice(b"\"><v>");
                        push_f64_xml(buf, *n);
                        buf.extend_from_slice(b"</v></c>");
                    } else {
                        buf.extend_from_slice(b"\" t=\"e\"><v>#NUM!</v></c>");
                    }
                    return Ok(());
                }
                Value::Bool(b) => {
                    buf.extend_from_slice(b"<c r=\"");
                    push_a1(buf, key.row, key.col);
                    if let Some(xf) = xf {
                        buf.extend_from_slice(b"\" s=\"");
                        push_u16(buf, xf);
                    }
                    buf.extend_from_slice(if *b {
                        b"\" t=\"b\"><v>1</v></c>"
                    } else {
                        b"\" t=\"b\"><v>0</v></c>"
                    });
                    return Ok(());
                }
                Value::Error(e) => {
                    buf.extend_from_slice(b"<c r=\"");
                    push_a1(buf, key.row, key.col);
                    if let Some(xf) = xf {
                        buf.extend_from_slice(b"\" s=\"");
                        push_u16(buf, xf);
                    }
                    buf.extend_from_slice(b"\" t=\"e\"><v>");
                    buf.extend_from_slice(e.text().as_bytes());
                    buf.extend_from_slice(b"</v></c>");
                    return Ok(());
                }
                Value::Text(s) => {
                    if s.unpaired_units().is_none() {
                        buf.extend_from_slice(b"<c r=\"");
                        push_a1(buf, key.row, key.col);
                        if let Some(xf) = xf {
                            buf.extend_from_slice(b"\" s=\"");
                            push_u16(buf, xf);
                        }
                        if let Some(sst_idx) = sst.and_then(|m| m.get_arc(s)) {
                            buf.extend_from_slice(b"\" t=\"s\"><v>");
                            push_u32(buf, sst_idx);
                            buf.extend_from_slice(b"</v></c>");
                        } else {
                            buf.extend_from_slice(b"\" t=\"inlineStr\"><is><t xml:space=\"preserve\">");
                            crate::xml_text::push_xstring_text(buf, s.as_ref());
                            buf.extend_from_slice(b"</t></is></c>");
                        }
                        return Ok(());
                    }
                }
            },
            crate::store::CellView::Shared { .. } => unreachable!("shared formula has_formula() == true"),
        }
    }

    // Fast path for unprefixed ordinary scalar formula cells (no CSE array / spill shape / dynamic meta).
    if source_formula.is_none()
        && prefix.is_empty()
        && let Some(formula_ref) = cell.formula_ref()
        && {
            let f_check: &str = match formula_ref {
                crate::store::FormulaRef::Arc(a) => a.as_ref(),
                crate::store::FormulaRef::Shared { template, .. } => template.master_arc().as_ref(),
            };
            !crate::formula::is_table_formula(f_check)
        }
        && (arrays.is_empty() || !arrays.contains_key(&key))
        && (sheet.spill_shapes.is_empty() || !sheet.spill_shapes.contains_key(&key))
        && (sheet.declared_dynamic_formulas.is_empty()
            || !sheet.declared_dynamic_formulas.contains(&key))
    {
        let shared_cell = shared.and_then(|sp| sp.lookup(key));
        if shared_cell.is_some()
            || !(cm_index.is_some() && formula_ref_needs_dynamic_meta(formula_ref))
        {
            buf.extend_from_slice(b"<c r=\"");
            push_a1(buf, key.row, key.col);
            if let Some(xf) = xf {
                buf.extend_from_slice(b"\" s=\"");
                push_u16(buf, xf);
            }
            let val_cow = cell.value();
            match val_cow.as_ref() {
                Value::Empty => {
                    buf.extend_from_slice(b"\">");
                    push_scalar_formula_tag_ref(buf, key, formula_ref, shared_cell, formula_names);
                    buf.extend_from_slice(b"</c>");
                }
                Value::Number(n) => {
                    if n.is_finite() {
                        buf.extend_from_slice(b"\">");
                        push_scalar_formula_tag_ref(buf, key, formula_ref, shared_cell, formula_names);
                        buf.extend_from_slice(b"<v>");
                        push_f64_xml(buf, *n);
                        buf.extend_from_slice(b"</v></c>");
                    } else {
                        buf.extend_from_slice(b"\" t=\"e\">");
                        push_scalar_formula_tag_ref(buf, key, formula_ref, shared_cell, formula_names);
                        buf.extend_from_slice(b"<v>#NUM!</v></c>");
                    }
                }
                Value::Bool(b) => {
                    buf.extend_from_slice(b"\" t=\"b\">");
                    push_scalar_formula_tag_ref(buf, key, formula_ref, shared_cell, formula_names);
                    buf.extend_from_slice(if *b {
                        b"<v>1</v></c>"
                    } else {
                        b"<v>0</v></c>"
                    });
                }
                Value::Error(e) => {
                    buf.extend_from_slice(b"\" t=\"e\">");
                    push_scalar_formula_tag_ref(buf, key, formula_ref, shared_cell, formula_names);
                    buf.extend_from_slice(b"<v>");
                    buf.extend_from_slice(e.text().as_bytes());
                    buf.extend_from_slice(b"</v></c>");
                }
                Value::Text(s) => {
                    buf.extend_from_slice(b"\" t=\"str\">");
                    push_scalar_formula_tag_ref(buf, key, formula_ref, shared_cell, formula_names);
                    buf.extend_from_slice(b"<v>");
                    if s.unpaired_units().is_none() {
                        crate::xml_text::push_xstring_text(buf, s.as_ref());
                    } else {
                        buf.extend_from_slice(encode_cell_text_xml(s).as_bytes());
                    }
                    buf.extend_from_slice(b"</v></c>");
                }
            }
            return Ok(());
        }
    }

    let cell_cow = cell.to_cow();
    let cell = cell_cow.as_ref();

    let mut a1_buf = [0u8; 16];
    let reference = format_a1_buf(key.row, key.col, &mut a1_buf);
    if cell.formula.is_none() && matches!(cell.value, Value::Empty) {
        if let Some(xf) = xf {
            write_styled_blank_buf(buf, key, xf, prefix);
        }
        return Ok(());
    }

    let mut start = format!("<{prefix}c r=\"{reference}\"");
    if let Some(xf) = xf {
        use std::fmt::Write as _;
        let _ = write!(start, " s=\"{xf}\"");
    }

    if has_valid_runs {
        let runs = runs.unwrap();
        buf.extend_from_slice(start.as_bytes());
        buf.extend_from_slice(b" t=\"inlineStr\">");
        buf.extend_from_slice(encode_rich_inline(runs, prefix, cell).as_bytes());
        buf.extend_from_slice(b"</");
        buf.extend_from_slice(prefix.as_bytes());
        buf.extend_from_slice(b"c>");
        return Ok(());
    }

    if cell.formula.is_none() {
        match &cell.value {
            Value::Empty => unreachable!(),
            Value::Number(n) => {
                buf.extend_from_slice(start.as_bytes());
                if n.is_finite() {
                    buf.extend_from_slice(b"><");
                    buf.extend_from_slice(prefix.as_bytes());
                    buf.extend_from_slice(b"v>");
                    push_f64_xml(buf, *n);
                    buf.extend_from_slice(b"</");
                    buf.extend_from_slice(prefix.as_bytes());
                    buf.extend_from_slice(b"v></");
                    buf.extend_from_slice(prefix.as_bytes());
                    buf.extend_from_slice(b"c>");
                } else {
                    write!(buf, " t=\"e\"><{prefix}v>#NUM!</{prefix}v></{prefix}c>")?;
                }
            }
            Value::Bool(b) => {
                buf.extend_from_slice(start.as_bytes());
                write!(
                    buf,
                    " t=\"b\"><{prefix}v>{}</{prefix}v></{prefix}c>",
                    u8::from(*b)
                )?;
            }
            Value::Error(e) => {
                buf.extend_from_slice(start.as_bytes());
                write!(
                    buf,
                    " t=\"e\"><{prefix}v>{}</{prefix}v></{prefix}c>",
                    e.text()
                )?;
            }
            Value::Text(s) => {
                let text: &str = s.as_ref();
                if s.unpaired_units().is_some() {
                    buf.extend_from_slice(start.as_bytes());
                    write!(buf, " t=\"str\"><{prefix}v>{}</{prefix}v></{prefix}c>", encode_cell_text_xml(s))?;
                } else if let Some(sst_idx) = sst.and_then(|m| m.get_arc(s)) {
                    buf.extend_from_slice(start.as_bytes());
                    write!(buf, " t=\"s\"><{prefix}v>{sst_idx}</{prefix}v></{prefix}c>")?;
                } else {
                    buf.extend_from_slice(start.as_bytes());
                    write!(
                        buf,
                        " t=\"inlineStr\"><{prefix}is><{prefix}t xml:space=\"preserve\">{}</{prefix}t></{prefix}is></{prefix}c>",
                        crate::xml_text::xstring_text(text)
                    )?;
                }
            }
        }
        return Ok(());
    }

    // Formula cell (scalar, fixed CSE array, or dynamic spill array).
    let f_raw = cell.formula.as_deref().unwrap();
    let f_xml = encode_formula_xml(f_raw, formula_names, source_formula);
    let shape = sheet
        .spill_shapes
        .get(&key)
        .copied()
        .or_else(|| sheet.declared_dynamic_formulas.contains(&key).then_some((1, 1)))
        .or_else(|| crate::formula_needs_dynamic_meta(f_raw).then_some((1, 1)));
    let f_tag = if let Some((row,col)) = crate::formula::parse_table_formula(f_raw) {
        if let Some(&rect) = arrays.get(&key) {
            let range = super::dynamic::reference(rect);
            let a1 = |(r,c)| crate::model::cell_name(r,c);
            let attrs = match (row,col) {
                (Some(r),Some(c)) => format!("dt2D=\"1\" dtr=\"1\" r1=\"{}\" r2=\"{}\"",a1(r),a1(c)),
                (Some(r),None) => format!("dtr=\"1\" r1=\"{}\"",a1(r)),
                (None,Some(c)) => format!("r1=\"{}\"",a1(c)),
                _ => anyhow::bail!("模拟运算表缺少输入单元格"),
            };
            format!("<{prefix}f t=\"dataTable\" ref=\"{range}\" {attrs}/>")
        } else if sheet.arrays.iter().any(|&(_, (r,c,r2,c2))| r<=key.row && key.row<=r2 && c<=key.col && key.col<=c2) {
            String::new()
        } else {
            format!("<{prefix}f>{f_xml}</{prefix}f>")
        }
    } else if let Some(&rect) = arrays.get(&key) {
        let range = super::dynamic::reference(rect);
        format!("<{prefix}f t=\"array\" ref=\"{range}\">{f_xml}</{prefix}f>")
    } else if let Some((h, w)) = shape {
        if let Some(cm) = cm_index {
            let rect = (
                key.row,
                key.col,
                key.row
                    .checked_add(h.saturating_sub(1))
                    .context("数组越界")?,
                key.col
                    .checked_add(w.saturating_sub(1))
                    .context("数组越界")?,
            );
            if rect.2 < crate::sync::MAX_ROWS && rect.3 < crate::sync::MAX_COLS {
                use std::fmt::Write as _;
                let _ = write!(start, " cm=\"{cm}\"");
                let range = super::dynamic::reference(rect);
                format!("<{prefix}f t=\"array\" ref=\"{range}\">{f_xml}</{prefix}f>")
            } else {
                format!("<{prefix}f>{f_xml}</{prefix}f>")
            }
        } else {
            format!("<{prefix}f>{f_xml}</{prefix}f>")
        }
    } else {
        match shared.and_then(|sp| sp.lookup(key)) {
            Some(SharedCell::Master { r_end, si }) => format!(
                "<{prefix}f t=\"shared\" ref=\"{}:{}\" si=\"{si}\">{f_xml}</{prefix}f>",
                crate::model::cell_name(key.row, key.col),
                crate::model::cell_name(r_end, key.col),
            ),
            Some(SharedCell::Child { si }) => format!("<{prefix}f t=\"shared\" si=\"{si}\"/>"),
            None => format!("<{prefix}f>{f_xml}</{prefix}f>"),
        }
    };

    buf.extend_from_slice(start.as_bytes());
    match &cell.value {
        Value::Empty => {
            write!(buf, ">{f_tag}</{prefix}c>")?;
        }
        Value::Number(n) => {
            if n.is_finite() {
                buf.push(b'>');
                buf.extend_from_slice(f_tag.as_bytes());
                buf.push(b'<');
                buf.extend_from_slice(prefix.as_bytes());
                buf.extend_from_slice(b"v>");
                push_f64_xml(buf, *n);
                buf.extend_from_slice(b"</");
                buf.extend_from_slice(prefix.as_bytes());
                buf.extend_from_slice(b"v></");
                buf.extend_from_slice(prefix.as_bytes());
                buf.extend_from_slice(b"c>");
            } else {
                write!(
                    buf,
                    " t=\"e\">{f_tag}<{prefix}v>#NUM!</{prefix}v></{prefix}c>"
                )?;
            }
        }
        Value::Bool(b) => {
            write!(
                buf,
                " t=\"b\">{f_tag}<{prefix}v>{}</{prefix}v></{prefix}c>",
                u8::from(*b)
            )?;
        }
        Value::Error(e) => {
            write!(
                buf,
                " t=\"e\">{f_tag}<{prefix}v>{}</{prefix}v></{prefix}c>",
                e.text()
            )?;
        }
        Value::Text(s) => {
            write!(
                buf,
                " t=\"str\">{f_tag}<{prefix}v>{}</{prefix}v></{prefix}c>",
                encode_cell_text_xml(s)
            )?;
        }
    }
    Ok(())
}

fn write_styled_blank_buf(buf: &mut Vec<u8>, key: CellRef, xf: u16, prefix: &str) {
    buf.push(b'<');
    buf.extend_from_slice(prefix.as_bytes());
    buf.extend_from_slice(b"c r=\"");
    push_a1(buf, key.row, key.col);
    buf.extend_from_slice(b"\" s=\"");
    push_u16(buf, xf);
    buf.extend_from_slice(b"\"/>");
}

pub(super) fn sheet_styled_bounds(sheet: &Sheet) -> Option<(u32, u32, u32, u32)> {
    let mut bounds = sheet.used_bounds();
    if let Some((max_r, max_c)) = sheet.styles.max_coords() {
        if let Some((first_pos, _)) = sheet.styles.iter().next() {
            // Styles are column-major within each page. Probe only the
            // first occupied row of each column in the earliest page.
            let mut min_r = first_pos.row;
            if let Some((page_id, page)) = sheet.styles.iter_pages().next() {
                for col in page.iter_nonempty_cols(0, u32::MAX) {
                    if let Some((key, _)) = page
                        .get_col(col)
                        .and_then(|slab| slab.iter_entries_in(page_id, col, 0, u32::MAX).next())
                    {
                        min_r = min_r.min(key.row);
                    }
                }
            }
            let mut min_c = first_pos.col;
            if let Some((_, l, _, _)) = bounds {
                min_c = min_c.min(l);
            }
            for (_, page) in sheet.styles.iter_pages() {
                if let Some(c) = page.iter_nonempty_cols(0, min_c).next() {
                    min_c = min_c.min(c);
                }
            }
            bounds = Some(match bounds {
                Some((t, l, b, r)) => (t.min(min_r), l.min(min_c), b.max(max_r), r.max(max_c)),
                None => (min_r, min_c, max_r, max_c),
            });
        }
    }
    bounds
}

fn sheet_row_span_bounds(
    sheet: &Sheet,
    styled_bounds: Option<(u32, u32, u32, u32)>,
) -> Option<(u32, u32)> {
    let mut range: Option<(u32, u32)> = styled_bounds.map(|(t, _, b, _)| (t, b));
    let mut merge = |lo: u32, hi: u32| {
        let lo = lo.min(crate::sync::MAX_ROWS - 1);
        let hi = hi.min(crate::sync::MAX_ROWS - 1);
        if lo <= hi {
            range = Some(match range {
                Some((a, b)) => (a.min(lo), b.max(hi)),
                None => (lo, hi),
            });
        }
    };
    let heights = crate::patch::layout_xml::projected_rows(&sheet.rows).1;
    if let (Some(f), Some(l)) = (heights.first(), heights.last()) {
        if f.start < crate::sync::MAX_ROWS {
            merge(f.start, l.end);
        }
    }
    if let (Some(f), Some(l)) = (
        sheet.hidden_rows.intervals().first(),
        sheet.hidden_rows.intervals().last(),
    ) {
        if f.0 < crate::sync::MAX_ROWS {
            merge(f.0, l.1);
        }
    }
    if let (Some(f), Some(l)) = (
        sheet.hidden_rows_user.intervals().first(),
        sheet.hidden_rows_user.intervals().last(),
    ) {
        if f.0 < crate::sync::MAX_ROWS {
            merge(f.0, l.1);
        }
    }
    if let (Some(f), Some(l)) = (
        sheet.row_styles.spans().first(),
        sheet.row_styles.spans().last(),
    ) {
        if f.start < crate::sync::MAX_ROWS {
            merge(f.start, l.end);
        }
    }
    for (&r, &lv) in &sheet.row_levels {
        if lv > 0 && r < crate::sync::MAX_ROWS {
            merge(r, r);
        }
    }
    range
}

fn sheet_estimated_work(sheet: &Sheet) -> usize {
    let row_h_work: usize = crate::patch::layout_xml::projected_rows(&sheet.rows)
        .1
        .iter()
        .filter(|s| s.start < crate::sync::MAX_ROWS)
        .map(|s| (s.end.min(crate::sync::MAX_ROWS - 1) - s.start) as usize + 1)
        .sum();
    sheet
        .len()
        .saturating_add(sheet.styles.len())
        .saturating_add(row_h_work)
        .saturating_add(sheet.hidden_rows.len())
        .saturating_add(sheet.hidden_rows_user.len())
}

struct RowMetaCursor<'a> {
    ht_spans: &'a [crate::layout::Span],
    ht_idx: usize,
    ht_cur: u32,
    hid1: &'a [(u32, u32)],
    hid1_idx: usize,
    hid1_cur: u32,
    hid2: &'a [(u32, u32)],
    hid2_idx: usize,
    hid2_cur: u32,
    row_xfs: &'a [crate::layout::StyleSpan],
    xf_idx: usize,
    xf_cur: u32,
    row_levels: &'a [(u32, u8)],
    lv_idx: usize,
    r2: u32,
}

impl<'a> RowMetaCursor<'a> {
    fn new(
        sheet: &'a Sheet,
        row_xfs: &'a [crate::layout::StyleSpan],
        row_levels: &'a [(u32, u8)],
        r1: u32,
        r2: u32,
    ) -> Self {
        let ht_spans = crate::patch::layout_xml::projected_rows(&sheet.rows).1;
        let ht_idx = ht_spans.partition_point(|s| s.end < r1);
        let hid1 = sheet.hidden_rows.intervals();
        let hid1_idx = hid1.partition_point(|&(_, hi)| hi < r1);
        let hid2 = sheet.hidden_rows_user.intervals();
        let hid2_idx = hid2.partition_point(|&(_, hi)| hi < r1);
        let xf_idx = row_xfs.partition_point(|s| s.end < r1);
        let lv_idx = row_levels.partition_point(|&(r, _)| r < r1);
        Self {
            ht_spans,
            ht_idx,
            ht_cur: r1,
            hid1,
            hid1_idx,
            hid1_cur: r1,
            hid2,
            hid2_idx,
            hid2_cur: r1,
            row_xfs,
            xf_idx,
            xf_cur: r1,
            row_levels,
            lv_idx,
            r2,
        }
    }

    #[inline]
    fn peek_row(&self) -> u32 {
        let mut best = u32::MAX;
        if let Some(s) = self.ht_spans.get(self.ht_idx) {
            let cand = s.start.max(self.ht_cur);
            if cand <= s.end && cand <= self.r2 {
                best = best.min(cand);
            }
        }
        if let Some(&(lo, hi)) = self.hid1.get(self.hid1_idx) {
            let cand = lo.max(self.hid1_cur);
            if cand <= hi && cand <= self.r2 {
                best = best.min(cand);
            }
        }
        if let Some(&(lo, hi)) = self.hid2.get(self.hid2_idx) {
            let cand = lo.max(self.hid2_cur);
            if cand <= hi && cand <= self.r2 {
                best = best.min(cand);
            }
        }
        if let Some(s) = self.row_xfs.get(self.xf_idx) {
            let cand = s.start.max(self.xf_cur);
            if cand <= s.end && cand <= self.r2 {
                best = best.min(cand);
            }
        }
        if let Some(&(r, _)) = self.row_levels.get(self.lv_idx)
            && r <= self.r2
        {
            best = best.min(r);
        }
        best
    }

    #[inline]
    fn take_at(&mut self, r: u32) -> (Option<f32>, bool, Option<u16>, Option<u8>) {
        let mut ht = None;
        if let Some(s) = self.ht_spans.get(self.ht_idx) {
            let cand = s.start.max(self.ht_cur);
            if cand == r && r <= s.end {
                ht = Some(s.size);
                self.ht_cur = r.saturating_add(1);
                if self.ht_cur > s.end {
                    self.ht_idx += 1;
                }
            }
        }
        let mut hidden = false;
        if let Some(&(lo, hi)) = self.hid1.get(self.hid1_idx) {
            let cand = lo.max(self.hid1_cur);
            if cand == r && r <= hi {
                hidden = true;
                self.hid1_cur = r.saturating_add(1);
                if self.hid1_cur > hi {
                    self.hid1_idx += 1;
                }
            }
        }
        if let Some(&(lo, hi)) = self.hid2.get(self.hid2_idx) {
            let cand = lo.max(self.hid2_cur);
            if cand == r && r <= hi {
                hidden = true;
                self.hid2_cur = r.saturating_add(1);
                if self.hid2_cur > hi {
                    self.hid2_idx += 1;
                }
            }
        }
        let mut row_xf = None;
        if let Some(s) = self.row_xfs.get(self.xf_idx) {
            let cand = s.start.max(self.xf_cur);
            if cand == r && r <= s.end {
                row_xf = Some(s.style_id);
                self.xf_cur = r.saturating_add(1);
                if self.xf_cur > s.end {
                    self.xf_idx += 1;
                }
            }
        }
        let row_lv = if let Some(&(lr, lv)) = self.row_levels.get(self.lv_idx)
            && lr == r
        {
            self.lv_idx += 1;
            Some(lv)
        } else {
            None
        };
        (ht, hidden, row_xf, row_lv)
    }
}

#[inline]
fn write_row_open_tag(
    buf: &mut Vec<u8>,
    prefix: &str,
    r: u32,
    ht: Option<f32>,
    ht_custom: bool,
    hidden: bool,
    row_xf: Option<u16>,
    row_lv: Option<u8>,
    self_closing: bool,
) {
    buf.push(b'<');
    buf.extend_from_slice(prefix.as_bytes());
    buf.extend_from_slice(b"row r=\"");
    push_u32(buf, r + 1);
    buf.push(b'"');
    if let Some(xf) = row_xf {
        buf.extend_from_slice(b" s=\"");
        push_u16(buf, xf);
        buf.extend_from_slice(b"\" customFormat=\"1\"");
    }
    if let Some(px) = ht {
        buf.extend_from_slice(b" ht=\"");
        push_pt_2dec(buf, px);
        if ht_custom {
            buf.extend_from_slice(b"\" customHeight=\"1\"");
        } else {
            buf.push(b'"');
        }
    }
    if hidden {
        buf.extend_from_slice(b" hidden=\"1\"");
    }
    if let Some(lv) = row_lv.filter(|&l| l > 0) {
        buf.extend_from_slice(b" outlineLevel=\"");
        push_u32(buf, u32::from(lv));
        buf.push(b'"');
    }
    if self_closing {
        buf.extend_from_slice(b"/>");
    } else {
        buf.push(b'>');
    }
}

#[inline]
fn style_page_get(pg: Option<&std::sync::Arc<crate::store::StylePage>>, r: u32, c: u32) -> Option<u16> {
    pg.and_then(|p| p.cols.get(c))
        .and_then(|col| col.get(r % crate::store::PAGE_ROWS).copied())
}

#[allow(clippy::too_many_arguments)]
fn write_band_rows_streaming(
    buf: &mut Vec<u8>,
    mut flush_to: Option<&mut dyn Write>,
    sheet: &Sheet,
    arrays: &HashMap<CellRef, (u32, u32, u32, u32)>,
    sst: Option<SheetSstLookup<'_>>,
    direct_xf: &[Option<u16>],
    orig_xf: Option<&OrigXfContext<'_>>,
    row_xfs: &[crate::layout::StyleSpan],
    row_levels: &[(u32, u8)],
    r1: u32,
    r2: u32,
    shared: Option<&SharedFormulaPlan>,
    formula_names: &crate::FormulaNames,
    prefix: &str,
    cm_index: Option<u32>,
    omitted: &std::collections::HashSet<CellRef>,
) -> Result<()> {
    let lookup_xf = |id: u16| -> Result<u16> {
        direct_xf
            .get(usize::from(id))
            .copied()
            .flatten()
            .context("直接样式表缺少单元格样式")
    };
    let has_col_styles = !sheet.col_styles.is_empty();
    let col_style_lut: Vec<Option<u16>> = if has_col_styles {
        let max_col = sheet
            .col_styles
            .spans_in_range(0, 16_383)
            .last()
            .map_or(0, |s| (s.end as usize) + 1);
        let mut lut = vec![None; max_col];
        for span in sheet.col_styles.spans_in_range(0, 16_383) {
            for slot in &mut lut[span.start as usize..=span.end as usize] {
                *slot = Some(span.style_id);
            }
        }
        lut
    } else {
        Vec::new()
    };
    let col_style_of = |col: u32| -> Option<u16> {
        if !has_col_styles {
            None
        } else if let Some(&sid) = col_style_lut.get(col as usize) {
            sid
        } else if col >= 16_384 {
            sheet.col_styles.get(&col).copied()
        } else {
            None
        }
    };
    let xf_for = |key: CellRef,
                  explicit: Option<u16>,
                  row_style: Option<u16>,
                  base_page: Option<&std::sync::Arc<crate::store::StylePage>>,
                  nc_page: Option<&std::sync::Arc<crate::store::StylePage>>|
     -> Result<Option<u16>> {
        let inherited = row_style.or_else(|| col_style_of(key.col));
        if let Some(ctx) = orig_xf {
            if let Some(overrides) = ctx.xf_overrides
                && let Some(&ov) = overrides.get(&key)
            {
                return Ok(ov);
            }
            if explicit.is_some() || style_page_get(nc_page, key.row, key.col).is_some() {
                let sid = explicit.unwrap_or(0);
                let base_sid = style_page_get(base_page, key.row, key.col);
                let unchanged = !ctx.style_edits.contains(&key)
                    && ctx
                        .style_unchanged
                        .get(usize::from(sid))
                        .copied()
                        .unwrap_or(false)
                    && (base_sid == explicit || (sid == 0 && base_sid.unwrap_or(0) == 0));
                if unchanged {
                    if let Some(raw) = style_page_get(nc_page, key.row, key.col) {
                        return Ok(Some(raw));
                    }
                    if sid == 0 {
                        return Ok(inherited.map(|_| 0));
                    }
                    if let Some(canon) = ctx.canonical_xf.get(usize::from(sid)).copied().flatten() {
                        return Ok(Some(canon));
                    }
                }
                if sid == 0 {
                    return Ok(inherited.map(|_| 0));
                }
                return Ok(Some(lookup_xf(sid)?));
            }
        }
        let sid = explicit.or(inherited);
        match sid {
            None => Ok(None),
            Some(0) if inherited.is_none() => Ok(None),
            Some(id) => Ok(Some(lookup_xf(id)?)),
        }
    };

    let plain_grid = sheet.styles.is_empty()
        && orig_xf.is_none()
        && row_xfs.is_empty()
        && row_levels.is_empty()
        && crate::patch::layout_xml::projected_rows(&sheet.rows).1.is_empty()
        && sheet.hidden_rows.is_empty()
        && sheet.hidden_rows_user.is_empty();
    if plain_grid {
        let mut open_row: Option<u32> = None;
        for (key, cell) in sheet.cells().iter_rect_views((r1, 0, r2, u32::MAX)) {
            if omitted.contains(&key) {
                continue;
            }
            if open_row != Some(key.row) {
                if open_row.is_some() {
                    buf.extend_from_slice(b"</");
                    buf.extend_from_slice(prefix.as_bytes());
                    buf.extend_from_slice(b"row>");
                    if let Some(w) = flush_to.as_deref_mut()
                        && buf.len() >= 128 * 1024
                    {
                        w.write_all(buf)?;
                        buf.clear();
                    }
                }
                buf.push(b'<');
                buf.extend_from_slice(prefix.as_bytes());
                buf.extend_from_slice(b"row r=\"");
                push_u32(buf, key.row + 1);
                buf.extend_from_slice(b"\">");
                open_row = Some(key.row);
            }
            let xf = col_style_of(key.col).map(lookup_xf).transpose()?;
            write_value_buf(buf, sheet, arrays, sst, key, cell, xf, prefix, cm_index, shared, formula_names, None)?;
        }
        if open_row.is_some() {
            buf.extend_from_slice(b"</");
            buf.extend_from_slice(prefix.as_bytes());
            buf.extend_from_slice(b"row>");
        }
        return Ok(());
    }

    let mut meta = RowMetaCursor::new(sheet, row_xfs, row_levels, r1, r2);
    let has_cell_styles = !sheet.styles.is_empty();
    let has_row_styles = !sheet.row_styles.is_empty();
    let p1 = r1 / crate::store::PAGE_ROWS;
    let p2 = r2 / crate::store::PAGE_ROWS;
    let mut page_styles: Vec<(CellRef, u16)> = Vec::new();
    let mut row_entries_buf: Vec<(CellRef, Option<crate::store::CellView<'_>>, Option<u16>)> =
        Vec::new();

    for p in p1..=p2 {
        let ps = (p * crate::store::PAGE_ROWS).max(r1);
        let pe = (p * crate::store::PAGE_ROWS + crate::store::PAGE_ROWS - 1).min(r2);
        if ps > pe {
            continue;
        }
        let base_page = orig_xf.and_then(|ctx| ctx.base_styles.page(p));
        let nc_page = orig_xf.and_then(|ctx| ctx.non_canonical_xfs.page(p));
        page_styles.clear();
        if has_cell_styles {
            page_styles.extend(sheet.styles.iter_rect((ps, 0, pe, u32::MAX)));
            page_styles.sort_unstable_by_key(|&(k, _)| (k.row, k.col));
        }
        let mut cell_it = sheet.cells().iter_rect_views((ps, 0, pe, u32::MAX)).peekable();
        let mut style_idx = 0usize;

        loop {
            let next_c = cell_it.peek().map_or(u32::MAX, |(k, _)| k.row);
            let next_s = page_styles.get(style_idx).map_or(u32::MAX, |&(k, _)| k.row);
            let next_m = meta.peek_row();
            let r = next_c.min(next_s).min(next_m);
            if r > pe {
                break;
            }
            let (ht, hidden, row_xf, row_lv) = meta.take_at(r);
            let row_style = if has_row_styles {
                sheet.row_styles.get(&r).copied()
            } else {
                None
            };
            row_entries_buf.clear();
            while cell_it.peek().is_some_and(|(k, _)| k.row == r)
                || page_styles.get(style_idx).is_some_and(|&(k, _)| k.row == r)
            {
                let c_col = cell_it
                    .peek()
                    .filter(|(k, _)| k.row == r)
                    .map_or(u32::MAX, |(k, _)| k.col);
                let s_col = page_styles
                    .get(style_idx)
                    .filter(|&&(k, _)| k.row == r)
                    .map_or(u32::MAX, |&(k, _)| k.col);
                let col = c_col.min(s_col);
                let key = CellRef::new(r, col);
                let cell_opt = if c_col == col {
                    let v = cell_it.next().unwrap().1;
                    (!omitted.contains(&key)).then_some(v)
                } else {
                    None
                };
                let explicit = if s_col == col {
                    let sid = page_styles[style_idx].1;
                    style_idx += 1;
                    Some(sid)
                } else {
                    None
                };
                let keep_raw_blank = cell_opt.is_none()
                    && explicit.is_some_and(|sid| {
                        orig_xf.is_some_and(|ctx| {
                            if let Some(ov) = ctx.xf_overrides
                                && let Some(&ov_xf) = ov.get(&key)
                            {
                                return ov_xf.is_some_and(|raw| raw != 0);
                            }
                            !ctx.style_edits.contains(&key)
                                && ctx
                                    .style_unchanged
                                    .get(usize::from(sid))
                                    .copied()
                                    .unwrap_or(false)
                                && style_page_get(base_page, r, col) == Some(sid)
                                && style_page_get(nc_page, r, col).is_some_and(|raw| raw != 0)
                        })
                    });
                if cell_opt.is_some()
                    || keep_raw_blank
                    || explicit.is_some_and(|id| {
                        id != 0 || row_style.is_some() || col_style_of(col).is_some()
                    })
                {
                    row_entries_buf.push((key, cell_opt, explicit));
                }
            }

            let ht_custom = ht.is_some() && !sheet.auto_row_heights.contains(&r);
            if row_entries_buf.is_empty() {
                if ht.is_some() || hidden || row_xf.is_some() || row_lv.is_some_and(|l| l > 0) {
                    write_row_open_tag(buf, prefix, r, ht, ht_custom, hidden, row_xf, row_lv, true);
                }
            } else {
                write_row_open_tag(buf, prefix, r, ht, ht_custom, hidden, row_xf, row_lv, false);
                for (key, cell_opt, explicit) in row_entries_buf.drain(..) {
                    if let Some(cell) = cell_opt {
                        let xf = xf_for(key, explicit, row_style, base_page, nc_page)?;
                        write_value_buf(buf, sheet, arrays, sst, key, cell, xf, prefix, cm_index, shared, formula_names, None)?;
                    } else if let Some(id) = explicit {
                        if let Some(xf) = xf_for(key, Some(id), row_style, base_page, nc_page)? {
                            write_styled_blank_buf(buf, key, xf, prefix);
                        }
                    }
                }
                buf.extend_from_slice(b"</");
                buf.extend_from_slice(prefix.as_bytes());
                buf.extend_from_slice(b"row>");
            }

            if let Some(w) = flush_to.as_deref_mut()
                && buf.len() >= 128 * 1024
            {
                w.write_all(buf)?;
                buf.clear();
            }
        }
    }
    Ok(())
}

fn prepare_row_meta_vecs(
    sheet: &Sheet,
    direct_xf: &[Option<u16>],
) -> Result<(Vec<crate::layout::StyleSpan>, Vec<(u32, u8)>)> {
    let mut row_xfs: Vec<crate::layout::StyleSpan> =
        Vec::with_capacity(sheet.row_styles.span_count());
    for s in sheet.row_styles.spans() {
        if s.start < crate::sync::MAX_ROWS {
            let xf = direct_xf
                .get(usize::from(s.style_id))
                .copied()
                .flatten()
                .context("直接样式表缺少行样式")?;
            row_xfs.push(crate::layout::StyleSpan::new(
                s.start,
                s.end.min(crate::sync::MAX_ROWS - 1),
                xf,
            ));
        }
    }

    let mut row_levels: Vec<(u32, u8)> = sheet
        .row_levels
        .iter()
        .filter_map(|(&r, &lv)| (lv > 0 && r < crate::sync::MAX_ROWS).then_some((r, lv)))
        .collect();
    row_levels.sort_unstable_by_key(|&(r, _)| r);
    Ok((row_xfs, row_levels))
}

fn write_sheet(
    mut out: impl Write,
    shell: &str,
    sheet: &Sheet,
    sst: Option<SheetSstLookup<'_>>,
    direct_xf: Option<&[Option<u16>]>,
    formula_names: &crate::FormulaNames,
) -> Result<()> {
    // Only the sparse, freshly generated template is parsed. Values are merged
    // from the ordered model iterator without materializing a second cell store.
    let doc = roxmltree::Document::parse(shell)?;
    let root = doc.root_element();
    let namespace = root
        .tag_name()
        .namespace()
        .context("新建工作表缺少命名空间")?;
    let dimension = root
        .children()
        .find(|n| n.has_tag_name((namespace, "dimension")))
        .and_then(|n| n.unqualified_attr_node("ref"));
    let data = root
        .children()
        .find(|n| n.has_tag_name((namespace, "sheetData")))
        .context("新建工作表缺少 sheetData")?;
    let mut bounds = sheet.used_bounds();
    let arrays = valid_arrays_map(sheet);
    let omitted = omitted_spills(sheet, &arrays, Some(1));

    let mut formats = std::collections::HashMap::new();
    if direct_xf.is_none() {
        formats.insert(0u16, 0u16);
        for stub in data.descendants().filter(|n| n.has_tag_name((namespace, "c"))) {
            let (r, c) = stub
                .unqualified_attr("r")
                .and_then(crate::sparse::parse_ref)
                .context("无效的模板单元格")?;
            bounds = Some(match bounds {
                Some((t, l, b, rr)) => (t.min(r), l.min(c), b.max(r), rr.max(c)),
                None => (r, c, r, c),
            });
            if sheet.contains(r, c)
                && let Some(id) = sheet.explicit_style_of(r, c)
            {
                let xf = stub
                    .unqualified_attr("s")
                    .map(str::parse::<u16>)
                    .transpose()?
                    .unwrap_or(0);
                formats.insert(id, xf);
            }
        }
        for row in data
            .children()
            .filter(|n| n.has_tag_name((namespace, "row")))
        {
            if let (Some(r), Some(raw)) = (row.unqualified_attr("r"), row.unqualified_attr("s"))
                && let Some(id) = r
                    .parse::<u32>()?
                    .checked_sub(1)
                    .and_then(|i| sheet.row_styles.get(&i))
            {
                formats.insert(*id, raw.parse()?);
            }
        }
        for col in root
            .children()
            .filter(|n| n.has_tag_name((namespace, "cols")))
            .flat_map(|cols| cols.children().filter(|n| n.has_tag_name((namespace, "col"))))
        {
            if let (Some(first), Some(last), Some(raw)) = (
                col.unqualified_attr("min"),
                col.unqualified_attr("max"),
                col.unqualified_attr("style"),
            ) {
                let xf = raw.parse()?;
                for c in first.parse::<u32>()?..=last.parse::<u32>()?.min(crate::sync::MAX_COLS) {
                    if let Some(id) = c.checked_sub(1).and_then(|c| sheet.col_styles.get(&c)) {
                        formats.insert(*id, xf);
                    }
                }
            }
        }
    } else if !sheet.styles.is_empty() {
        bounds = sheet_styled_bounds(sheet);
    }

    let lookup_xf = |id: u16| -> Result<u16> {
        if let Some(table) = direct_xf {
            table
                .get(usize::from(id))
                .copied()
                .flatten()
                .context("直接样式表缺少单元格样式")
        } else {
            formats.get(&id).copied().context("模板缺少单元格样式")
        }
    };

    let mut header = if let Some(dimension) = dimension {
        let reference = match bounds {
            Some((top, left, bottom, right)) => {
                let first = crate::model::cell_name(top, left);
                let end = crate::model::cell_name(bottom, right);
                if first == end {
                    first
                } else {
                    format!("{first}:{end}")
                }
            }
            None => "A1".to_owned(),
        };
        let dim = dimension.range_value();
        let mut h = String::with_capacity(data.range().start + reference.len() + 32);
        h.push_str(&shell[..dim.start]);
        h.push_str(&reference);
        h.push_str(&shell[dim.end..data.range().start]);
        h
    } else {
        shell[..data.range().start].to_owned()
    };

    if direct_xf.is_some() && !sheet.col_styles.is_empty() {
        let mut col_updates: BTreeMap<u32, Option<u16>> = BTreeMap::new();
        for (&col, &sid) in sheet.col_styles.iter() {
            col_updates.insert(col, Some(lookup_xf(sid)?));
        }
        header = crate::patch::layout_xml::styled_columns(&header, &col_updates)?;
    }

    const FLUSH_AT: usize = 128 * 1024;
    let mut buf: Vec<u8> = Vec::with_capacity(FLUSH_AT + 16 * 1024);

    let shared = SharedFormulaPlan::build(sheet, &arrays);

    // Direct empty-<sheetData/> (or empty layout-only <row .../> stubs) fast path:
    // stream all cells + styles + row metadata directly!
    let only_empty_layout_rows = data.children().all(|n| {
        !n.is_element()
            || (n.has_tag_name((namespace, "row"))
                && !n.children().any(|c| c.is_element())
                && n.attributes().all(|a| {
                    matches!(
                        a.name(),
                        "r" | "ht" | "customHeight" | "hidden" | "outlineLevel" | "s" | "customFormat" | "spans"
                    )
                }))
    });
    if let Some(dxf) = direct_xf
        && only_empty_layout_rows
    {
        buf.extend_from_slice(header.as_bytes());
        buf.extend_from_slice(b"<sheetData>");
        if let Some((top_r, bot_r)) = sheet_row_span_bounds(sheet, bounds) {
            let (row_xfs, row_levels) = prepare_row_meta_vecs(sheet, dxf)?;
            write_band_rows_streaming(
                &mut buf,
                Some(&mut out),
                sheet,
                &arrays,
                sst,
                dxf,
                None,
                &row_xfs,
                &row_levels,
                top_r,
                bot_r,
                shared.as_ref(),
                formula_names,
                "",
                Some(1),
                &omitted,
            )?;
        }
        buf.extend_from_slice(b"</sheetData>");
        buf.extend_from_slice(shell[data.range().end..].as_bytes());
        out.write_all(&buf)?;
        out.flush()?;
        return Ok(());
    }

    let xf_for = |key: CellRef, explicit: Option<u16>| -> Result<Option<u16>> {
        let inherited = if sheet.row_styles.is_empty() && sheet.col_styles.is_empty() {
            None
        } else {
            sheet
                .row_styles
                .get(&key.row)
                .or_else(|| sheet.col_styles.get(&key.col))
                .copied()
        };
        let sid = explicit.or(inherited);
        match sid {
            None => Ok(None),
            Some(0) if inherited.is_none() && direct_xf.is_some() => Ok(None),
            Some(id) => Ok(Some(lookup_xf(id)?)),
        }
    };

    buf.extend_from_slice(header.as_bytes());
    buf.extend_from_slice(b"<sheetData>");

    let mut direct_row_styles: Vec<(u32, u16)> =
        if direct_xf.is_some() && !sheet.row_styles.is_empty() {
            let mut v: Vec<(u32, u16)> = sheet
                .row_styles
                .iter()
                .map(|(&r, &sid)| (r, sid))
                .collect();
            v.sort_unstable_by_key(|&(r, _)| r);
            v
        } else {
            Vec::new()
        };
    let mut row_style_iter = direct_row_styles.drain(..).peekable();
    let mut rows = data.children().filter(|n| n.is_element()).peekable();

    let use_merged_styles = direct_xf.is_some() && !sheet.styles.is_empty();
    let mut merged_iter = if use_merged_styles {
        Some(sheet.iter_with_styles().peekable())
    } else {
        None
    };
    let mut plain_iter = if !use_merged_styles {
        Some(sheet.iter_cells_with_explicit_style().peekable())
    } else {
        None
    };

    let peek_entry = |merged: &mut Option<std::iter::Peekable<_>>,
                      plain: &mut Option<std::iter::Peekable<_>>|
     -> Option<CellRef> {
        if let Some(it) = merged {
            it.peek().map(|(k, _, _)| *k)
        } else if let Some(it) = plain {
            it.peek().map(|(k, _, _)| *k)
        } else {
            None
        }
    };

    loop {
        let model_row = peek_entry(&mut merged_iter, &mut plain_iter).map_or(u32::MAX, |k| k.row);
        let template_row = match rows.peek() {
            Some(n) if n.has_tag_name((namespace, "row")) => n
                .unqualified_attr("r")
                .and_then(|r| r.parse::<u32>().ok()?.checked_sub(1))
                .context("无效的模板行号")?,
            Some(_) => anyhow::bail!("工作表包含未知的行记录"),
            None => u32::MAX,
        };
        let style_row = row_style_iter.peek().map_or(u32::MAX, |&(r, _)| r);
        let r = model_row.min(template_row).min(style_row);
        if r == u32::MAX {
            break;
        }
        let row = (r == template_row).then(|| rows.next().unwrap());
        let row_xf = if r == style_row {
            let (_, sid) = row_style_iter.next().unwrap();
            Some(lookup_xf(sid)?)
        } else {
            None
        };

        if let Some(n) = row {
            let raw = &shell[n.range()];
            let mut reader = quick_xml::Reader::from_str(raw);
            reader.read_event()?;
            let tag = &raw[..reader.buffer_position() as usize];
            let start = tag
                .strip_suffix("/>")
                .or_else(|| tag.strip_suffix('>'))
                .context("无效的行标签")?;
            let mut open = String::with_capacity(start.len() + 32);
            if let Some(attr) = n.unqualified_attr_node("spans") {
                let span = attr.range();
                let base = n.range().start;
                open.push_str(&start[..span.start - base]);
                open.push_str(&start[span.end - base..]);
            } else {
                open.push_str(start);
            }
            open.push('>');
            if let Some(xf) = row_xf {
                open = crate::patch::layout_xml::styled_row(&open, Some(xf))?;
            }
            buf.extend_from_slice(open.as_bytes());
        } else if let Some(xf) = row_xf {
            buf.extend_from_slice(b"<row r=\"");
            push_u32(&mut buf, r + 1);
            buf.extend_from_slice(b"\" s=\"");
            push_u16(&mut buf, xf);
            buf.extend_from_slice(b"\" customFormat=\"1\">");
        } else {
            buf.extend_from_slice(b"<row r=\"");
            push_u32(&mut buf, r + 1);
            buf.extend_from_slice(b"\">");
        }

        let emit_entry = |buf: &mut Vec<u8>,
                          key: CellRef,
                          cell: Option<crate::store::CellView<'_>>,
                          explicit: Option<u16>,
                          override_xf: Option<u16>|
         -> Result<()> {
            let cell = cell.filter(|_| !omitted.contains(&key));
            if let Some(cell) = cell {
                let xf = match override_xf {
                    Some(xf) => Some(xf),
                    None => xf_for(key, explicit)?,
                };
                write_value_buf(buf, sheet, &arrays, sst, key, cell, xf, "", Some(1), shared.as_ref(), formula_names, None)?;
            } else if let Some(id) = explicit {
                if id != 0
                    || sheet.row_styles.contains_key(&key.row)
                    || sheet.col_styles.contains_key(&key.col)
                {
                    let xf = match override_xf {
                        Some(xf) => xf,
                        None => lookup_xf(id)?,
                    };
                    write_styled_blank_buf(buf, key, xf, "");
                }
            }
            Ok(())
        };

        for stub in row
            .into_iter()
            .flat_map(|n| n.children().filter(|n| n.is_element()))
        {
            ensure!(
                stub.has_tag_name((namespace, "c")),
                "新建模板包含未知的行内容"
            );
            let (sr, sc) = stub
                .unqualified_attr("r")
                .and_then(crate::sparse::parse_ref)
                .context("无效的模板单元格")?;
            ensure!(sr == r, "模板单元格行号不一致");
            while let Some((key, cell, explicit)) = if let Some(it) = &mut merged_iter {
                it.next_if(|(k, _, _)| k.row == r && k.col < sc)
            } else {
                plain_iter
                    .as_mut()
                    .unwrap()
                    .next_if(|(k, _, _)| k.row == r && k.col < sc)
                    .map(|(k, c, s)| (k, Some(c), s))
            } {
                emit_entry(&mut buf, key, cell, explicit, None)?;
            }
            if let Some((key, cell, explicit)) = if let Some(it) = &mut merged_iter {
                it.next_if(|(k, _, _)| k.row == r && k.col == sc)
            } else {
                plain_iter
                    .as_mut()
                    .unwrap()
                    .next_if(|(k, _, _)| k.row == r && k.col == sc)
                    .map(|(k, c, s)| (k, Some(c), s))
            } {
                let xf = stub.unqualified_attr("s").map(str::parse::<u16>).transpose()?;
                emit_entry(&mut buf, key, cell, explicit, xf)?;
            } else if stub.unqualified_attr("s").is_none() && sheet.explicit_style_of(sr, sc) == Some(0) {
                write_styled_blank_buf(&mut buf, CellRef::new(sr, sc), 0, "");
            } else {
                buf.extend_from_slice(shell[stub.range()].as_bytes());
            }
        }
        if let Some(it) = &mut merged_iter {
            while let Some((key, cell, explicit)) = it.next_if(|(k, _, _)| k.row == r) {
                emit_entry(&mut buf, key, cell, explicit, None)?;
            }
        } else if let Some(it) = &mut plain_iter {
            while let Some((key, cell, explicit)) = it.next_if(|(k, _, _)| k.row == r) {
                if omitted.contains(&key) {
                    continue;
                }
                write_value_buf(
                    &mut buf,
                    sheet,
                    &arrays,
                    sst,
                    key,
                    cell,
                    xf_for(key, explicit)?,
                    "",
                    Some(1),
                    shared.as_ref(),
                    formula_names,
                    None,
                )?;
            }
        }
        buf.extend_from_slice(b"</row>");
        if buf.len() >= FLUSH_AT {
            out.write_all(&buf)?;
            buf.clear();
        }
    }
    buf.extend_from_slice(b"</sheetData>");
    buf.extend_from_slice(shell[data.range().end..].as_bytes());
    out.write_all(&buf)?;
    out.flush()?;
    Ok(())
}

/// Each row band keeps a small row buffer and its compressed output. The XML
/// fragment verifier sees only complete worksheet rows, while CRC covers the
/// header and footer as well. A sync flush byte-aligns every non-final band.
struct DeflatedSheetBand {
    encoder: RawDeflateBlock,
    crc: flate2::Crc,
    length: u64,
    rows: XmlCheckState,
}

impl DeflatedSheetBand {
    fn new() -> Self {
        Self { encoder: RawDeflateBlock::new(2, 64 * 1024),
            crc: flate2::Crc::new(), length: 0, rows: XmlCheckState::new_fragment() }
    }

    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.encoder.append(bytes)?;
        self.crc.update(bytes);
        self.length += bytes.len() as u64;
        Ok(())
    }

    fn finish(self, last: bool) -> std::io::Result<(Vec<u8>, u32, u64, bool)> {
        let output = self.encoder.finish(last)?;
        Ok((output, self.crc.sum(), self.length, self.rows.finish_fragment()))
    }
}

impl Write for DeflatedSheetBand {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.append(bytes)?;
        self.rows.feed(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

/// Build pre-compressed RFC 1951 deflate chunks in memory for a large worksheet (including styled,
/// row-height, hidden-row, and outline-level sheets!) by parallelizing BOTH XML serialization and
/// raw deflate across CPU cores. Returns `Ok(None)` if the sheet is small or has template rows.
pub(super) fn write_sheet_parallel_zip(
    part: &str,
    shell: &str,
    sheet: &Sheet,
    sst: Option<SheetSstLookup<'_>>,
    direct_xf: &[Option<u16>],
    formula_names: &crate::FormulaNames,
) -> Result<Option<(PrecompressedEntry, Option<(u32, u64)>)>> {
    write_sheet_parallel_zip_bands(part, shell, sheet, sst, direct_xf, formula_names, 16)
}

pub(super) fn write_sheet_parallel_zip_bands(
    part: &str,
    shell: &str,
    sheet: &Sheet,
    sst: Option<SheetSstLookup<'_>>,
    direct_xf: &[Option<u16>],
    formula_names: &crate::FormulaNames,
    max_bands: usize,
) -> Result<Option<(PrecompressedEntry, Option<(u32, u64)>)>> {
    write_sheet_parallel_zip_bands_with_orig_xf(
        part,
        shell,
        sheet,
        sst,
        direct_xf,
        None,
        formula_names,
        max_bands,
        Some(1),
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_sheet_parallel_zip_bands_with_orig_xf(
    _part: &str,
    shell: &str,
    sheet: &Sheet,
    sst: Option<SheetSstLookup<'_>>,
    direct_xf: &[Option<u16>],
    orig_xf: Option<&OrigXfContext<'_>>,
    formula_names: &crate::FormulaNames,
    max_bands: usize,
    cm_index: Option<u32>,
    update_col_styles: bool,
) -> Result<Option<(PrecompressedEntry, Option<(u32, u64)>)>> {
    let est_work = sheet_estimated_work(sheet);
    if est_work < 32_768 {
        return Ok(None);
    }
    let doc = roxmltree::Document::parse(shell)?;
    let root = doc.root_element();
    let namespace = root
        .tag_name()
        .namespace()
        .context("新建工作表缺少命名空间")?;
    let root_raw = &shell[root.range()];
    let root_qname = root_raw
        .strip_prefix('<')
        .and_then(|s| {
            let end = s
                .bytes()
                .position(|b| b.is_ascii_whitespace() || b == b'>' || b == b'/')?;
            Some(&s[..end])
        })
        .unwrap_or("worksheet");
    let prefix_owned = root_qname
        .split_once(':')
        .map(|(p, _)| format!("{p}:"))
        .unwrap_or_default();
    let prefix = prefix_owned.as_str();
    let sd_empty = format!("<{prefix}sheetData/>");
    let sd_open = format!("<{prefix}sheetData>");
    let sd_close = format!("</{prefix}sheetData>");
    let dimension = root
        .children()
        .find(|n| n.has_tag_name((namespace, "dimension")))
        .and_then(|n| n.unqualified_attr_node("ref"));
    let data = root
        .children()
        .find(|n| n.has_tag_name((namespace, "sheetData")))
        .context("新建工作表缺少 sheetData")?;
    let only_empty_layout_rows = data.children().all(|n| {
        !n.is_element()
            || (n.has_tag_name((namespace, "row"))
                && !n.children().any(|c| c.is_element())
                && n.attributes().all(|a| {
                    matches!(
                        a.name(),
                        "r" | "ht" | "customHeight" | "hidden" | "outlineLevel" | "s" | "customFormat" | "spans"
                    )
                }))
    });
    if !only_empty_layout_rows {
        return Ok(None);
    }
    let styled_bounds = sheet_styled_bounds(sheet);
    let Some((top, bottom)) = sheet_row_span_bounds(sheet, styled_bounds) else {
        return Ok(None);
    };
    let arrays = valid_arrays_map(sheet);
    let omitted = omitted_spills(sheet, &arrays, cm_index);

    let lookup_xf = |id: u16| -> Result<u16> {
        direct_xf
            .get(usize::from(id))
            .copied()
            .flatten()
            .context("直接样式表缺少单元格样式")
    };

    let mut header = if let Some(dimension) = dimension {
        let reference = match styled_bounds {
            Some((dt, dl, db, dr)) => {
                let first = crate::model::cell_name(dt, dl);
                let end = crate::model::cell_name(db, dr);
                if first == end {
                    first
                } else {
                    format!("{first}:{end}")
                }
            }
            None => "A1".to_owned(),
        };
        let dim = dimension.range_value();
        let mut h = String::with_capacity(data.range().start + reference.len() + 32);
        h.push_str(&shell[..dim.start]);
        h.push_str(&reference);
        h.push_str(&shell[dim.end..data.range().start]);
        h
    } else {
        shell[..data.range().start].to_owned()
    };
    if update_col_styles && !sheet.col_styles.is_empty() {
        let mut col_updates: BTreeMap<u32, Option<u16>> = BTreeMap::new();
        for (&col, &sid) in sheet.col_styles.iter() {
            col_updates.insert(col, Some(lookup_xf(sid)?));
        }
        header = crate::patch::layout_xml::styled_columns_root(&header, root_qname, &col_updates)?;
    }
    let footer = &shell[data.range().end..];

    let mut shell_check = XmlCheckState::new_document();
    shell_check.feed(header.as_bytes());
    shell_check.feed(sd_empty.as_bytes());
    shell_check.feed(footer.as_bytes());
    let shell_ok = shell_check.finish_document(Some("worksheet"));

    let workers = super::save_parallelism(2)
        .min(max_bands.max(1))
        .clamp(1, 16);
    let (row_xfs, row_levels) = prepare_row_meta_vecs(sheet, direct_xf)?;
    let row_xfs_ref = row_xfs.as_slice();
    let row_levels_ref = row_levels.as_slice();
    let header_ref = header.as_str();
    let arrays_ref = &arrays;
    let shared_plan = SharedFormulaPlan::build(sheet, arrays_ref);
    let shared_ref = shared_plan.as_ref();
    let sd_open_ref = sd_open.as_bytes();
    let sd_close_ref = sd_close.as_bytes();

    if workers == 1 {
        let mut band = DeflatedSheetBand::new();
        band.append(header_ref.as_bytes())?;
        band.append(sd_open_ref)?;
        let mut buf = Vec::with_capacity(256 * 1024);
        write_band_rows_streaming(
            &mut buf,
            Some(&mut band),
            sheet,
            arrays_ref,
            sst,
            direct_xf,
            orig_xf,
            row_xfs_ref,
            row_levels_ref,
            top,
            bottom,
            shared_ref,
            formula_names,
            prefix,
            cm_index,
            &omitted,
        )?;
        band.write_all(&buf)?;
        band.append(sd_close_ref)?;
        band.append(footer.as_bytes())?;
        let (comp, crc, raw_len, frag_ok) = band.finish(true)?;
        return Ok(Some((
            PrecompressedEntry {
                crc,
                uncompressed_size: raw_len,
                chunks: vec![comp],
            },
            (shell_ok && frag_ok).then_some((crc, raw_len)),
        )));
    }

    let first_page_row = (top / crate::store::PAGE_ROWS) * crate::store::PAGE_ROWS;
    let row_span = bottom.saturating_sub(first_page_row).saturating_add(1);
    let raw_per = row_span.div_ceil(workers as u32);
    let band_rows = raw_per.div_ceil(256).max(1) * 256;
    let mut bands: Vec<(u32, u32)> = Vec::with_capacity(workers);
    let mut cur = first_page_row;
    while cur <= bottom {
        let lo = cur.max(top);
        let end_r = cur.saturating_add(band_rows - 1).min(bottom);
        bands.push((lo, end_r));
        if end_r == bottom {
            break;
        }
        cur = end_r + 1;
    }
    if bands.len() < 2 {
        let mut band = DeflatedSheetBand::new();
        band.append(header_ref.as_bytes())?;
        band.append(sd_open_ref)?;
        let mut buf = Vec::with_capacity(256 * 1024);
        write_band_rows_streaming(
            &mut buf,
            Some(&mut band),
            sheet,
            arrays_ref,
            sst,
            direct_xf,
            orig_xf,
            row_xfs_ref,
            row_levels_ref,
            top,
            bottom,
            shared_ref,
            formula_names,
            prefix,
            cm_index,
            &omitted,
        )?;
        band.write_all(&buf)?;
        band.append(sd_close_ref)?;
        band.append(footer.as_bytes())?;
        let (comp, crc, raw_len, frag_ok) = band.finish(true)?;
        return Ok(Some((
            PrecompressedEntry {
                crc,
                uncompressed_size: raw_len,
                chunks: vec![comp],
            },
            (shell_ok && frag_ok).then_some((crc, raw_len)),
        )));
    }

    let num_bands = bands.len();
    let results: std::sync::Mutex<Vec<Result<(usize, Vec<u8>, u32, u64, bool)>>> =
        std::sync::Mutex::new(Vec::with_capacity(num_bands));
    let next_band = std::sync::atomic::AtomicUsize::new(0);

    crate::formula::pool::run_parallel(num_bands, |_| loop {
        let idx = next_band.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(&(r1, r2)) = bands.get(idx) else {
            break;
        };
        let one = (|| -> Result<(usize, Vec<u8>, u32, u64, bool)> {
            let is_first = idx == 0;
            let is_last = idx + 1 == num_bands;
            let mut band = DeflatedSheetBand::new();
            if is_first {
                band.append(header_ref.as_bytes())?;
                band.append(sd_open_ref)?;
            }
            let mut buf = Vec::with_capacity(256 * 1024);
            write_band_rows_streaming(
                &mut buf, Some(&mut band), sheet, arrays_ref, sst, direct_xf, orig_xf,
                row_xfs_ref, row_levels_ref, r1, r2, shared_ref, formula_names,
                prefix, cm_index, &omitted,
            )?;
            band.write_all(&buf)?;
            if is_last {
                band.append(sd_close_ref)?;
                band.append(footer.as_bytes())?;
            }
            let (comp, crc, raw_len, frag_ok) = band.finish(is_last)?;
            Ok((idx, comp, crc, raw_len, frag_ok))
        })();
        results.lock().unwrap().push(one);
    });

    let mut ordered = Vec::with_capacity(num_bands);
    for item in results.into_inner().unwrap() {
        ordered.push(item?);
    }
    ordered.sort_unstable_by_key(|(idx, _, _, _, _)| *idx);
    let mut total_crc = 0u32;
    let mut total_len = 0u64;
    let mut all_ok = shell_ok;
    let mut comp_slices = Vec::with_capacity(num_bands);
    for (_, comp, crc, raw_len, frag_ok) in ordered {
        all_ok &= frag_ok;
        total_crc = if total_len == 0 {
            crc
        } else {
            crc32_combine(total_crc, crc, raw_len)
        };
        total_len += raw_len;
        comp_slices.push(comp);
    }
    Ok(Some((
        PrecompressedEntry {
            crc: total_crc,
            uncompressed_size: total_len,
            chunks: comp_slices,
        },
        all_ok.then_some((total_crc, total_len)),
    )))
}

/// Write a brand-new plain (unstyled, feature-free) worksheet directly for `xlsx_delta`.
pub(super) fn write_plain_new_sheet(
    sheet: &Sheet,
    formula_names: &crate::FormulaNames,
    out: &mut dyn Write,
) -> Result<Option<(u32, u64)>> {
    let mut vw = VerifiedXmlWriter::new(out);
    let arrays = HashMap::new();
    let omitted = omitted_spills(sheet, &arrays, None);
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    buf.extend_from_slice(
        b"<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">",
    );
    let shared_plan = SharedFormulaPlan::build(sheet, &arrays);
    let bounds = sheet.used_bounds();
    if let Some((top, left, bottom, right)) = bounds {
        let first = crate::model::cell_name(top, left);
        let end = crate::model::cell_name(bottom, right);
        buf.extend_from_slice(b"<dimension ref=\"");
        buf.extend_from_slice(first.as_bytes());
        if first != end {
            buf.push(b':');
            buf.extend_from_slice(end.as_bytes());
        }
        buf.extend_from_slice(b"\"/>");
    }
    write_initial_grid(sheet, &mut buf)?;
    if let Some((top, _, bottom, _)) = bounds {
        buf.extend_from_slice(b"<sheetData>");
        let mut open_row: Option<u32> = None;
        for (key, cell) in sheet.cells().iter_rect_views((top, 0, bottom, u32::MAX)) {
            if omitted.contains(&key) {
                continue;
            }
            if open_row != Some(key.row) {
                if open_row.is_some() {
                    buf.extend_from_slice(b"</row>");
                }
                buf.extend_from_slice(b"<row r=\"");
                push_u32(&mut buf, key.row + 1);
                buf.extend_from_slice(b"\">");
                open_row = Some(key.row);
            }
            write_value_buf(
                &mut buf,
                sheet,
                &arrays,
                None,
                key,
                cell,
                None,
                "",
                None,
                shared_plan.as_ref(),
                formula_names,
                None,
            )?;
            if buf.len() >= 128 * 1024 {
                vw.write_all(&buf)?;
                buf.clear();
            }
        }
        if open_row.is_some() {
            buf.extend_from_slice(b"</row>");
        }
        buf.extend_from_slice(b"</sheetData></worksheet>");
    } else {
        buf.extend_from_slice(b"<sheetData/></worksheet>");
    }
    vw.write_all(&buf)?;
    vw.finish(Some("worksheet"))
}

#[inline]
fn formula_ref_needs_dynamic_meta(fr: crate::store::FormulaRef<'_>) -> bool {
    match fr {
        crate::store::FormulaRef::Arc(a) => crate::formula_needs_dynamic_meta(a.as_ref()),
        crate::store::FormulaRef::Shared { template, dr, dc } => {
            if !template.has_mixed_range() && template.in_bounds(i64::from(dr), i64::from(dc)) {
                crate::formula_needs_dynamic_meta(template.master_arc().as_ref())
            } else {
                crate::formula_needs_dynamic_meta(fr.as_cow().as_ref())
            }
        }
    }
}

/// Spilled cells outside every rectangle of `covers` (anchors do not cover themselves).
fn spills_outside(
    sheet: &Sheet,
    covers: impl Iterator<Item = (CellRef, (u32, u32, u32, u32))>,
) -> std::collections::HashSet<CellRef> {
    let mut left: std::collections::HashSet<CellRef> = sheet.spilled.iter().copied().collect();
    for (anchor, (r1, c1, r2, c2)) in covers {
        if left.is_empty() {
            break;
        }
        // Walk whichever is smaller, so many small arrays do not each rescan every spilled cell.
        let area = (u64::from(r2 - r1) + 1) * (u64::from(c2 - c1) + 1);
        if area <= left.len() as u64 {
            for row in r1..=r2 {
                for col in c1..=c2 {
                    let key = CellRef::new(row, col);
                    if key != anchor {
                        left.remove(&key);
                    }
                }
            }
        } else {
            left.retain(|k| {
                *k == anchor || k.row < r1 || k.row > r2 || k.col < c1 || k.col > c2
            });
        }
    }
    left
}

/// Generated cells that no live spill or CSE array accounts for. Saving them would turn
/// them into user input that blocks the array for good.
pub(super) fn orphan_spills(sheet: &Sheet) -> std::collections::HashSet<CellRef> {
    let spills = sheet.spill_shapes.iter().filter(|(_, (h, w))| *h > 0 && *w > 0).map(
        |(&a, &(h, w))| (a, (a.row, a.col, a.row.saturating_add(h - 1), a.col.saturating_add(w - 1))),
    );
    spills_outside(sheet, spills.chain(sheet.arrays.iter().copied()))
}

/// Spilled cells to leave out of the sheet XML. Without dynamic-array metadata only cells
/// of the fixed `arrays` can be written back.
fn omitted_spills(
    sheet: &Sheet,
    arrays: &HashMap<CellRef, (u32, u32, u32, u32)>,
    cm_index: Option<u32>,
) -> std::collections::HashSet<CellRef> {
    if cm_index.is_some() {
        orphan_spills(sheet)
    } else {
        spills_outside(sheet, arrays.iter().map(|(&anchor, &rect)| (anchor, rect)))
    }
}

pub(super) fn has_dynamic(sheet: &Sheet) -> bool {
    let fixed: std::collections::HashSet<_> = sheet.arrays.iter().map(|(k, _)| k).collect();
    if sheet.spill_shapes.keys().chain(sheet.declared_dynamic_formulas.iter()).any(|k| {
        !fixed.contains(k) && sheet.get_view(k.row, k.col).is_some_and(|v| v.has_formula())
    }) {
        return true;
    }
    sheet.formula_cells().any(|(k, c)| {
        !fixed.contains(&k) && c.formula_ref().is_some_and(formula_ref_needs_dynamic_meta)
    })
}

/// Single-pass direct native streaming writer for fresh workbooks with no multi-part post-save patches.
pub(super) fn write_direct(path: &Path, wb: &Workbook) -> Result<FreshResult> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let sheet_names: Vec<&str> = wb.sheets.iter().map(|s| s.name.as_str()).collect();
    let part_names: Vec<String> = (0..wb.sheets.len())
        .map(|i| format!("xl/worksheets/sheet{}.xml", i + 1))
        .collect();
    let ordered_sheets: Vec<(&str, &Sheet)> = part_names
        .iter()
        .zip(wb.sheets.iter())
        .map(|(p, s)| (p.as_str(), s))
        .collect();

    let dynamic = wb.sheets.iter().any(has_dynamic);
    let full_calc = wb.needs_full_calc_on_load();
    let fresh_styles = FreshStyles::build(None, wb, &ordered_sheets)?;
    let direct_xf = fresh_styles.sid_to_xf.as_slice();
    let fresh_sst = FreshSst::build(None, SST_PART, &ordered_sheets)?;
    let fresh_audit = crate::audit::build_fresh_audit_parts(wb)?;
    let (ct, root_rels, wb_xml, wb_rels) = build_fresh_package_xmls(
        wb,
        &sheet_names,
        fresh_sst.is_some(),
        dynamic,
        fresh_audit.is_some(),
        full_calc,
        true,
    )?;

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    let mut trusted_parts: HashMap<String, (u32, u64)> = HashMap::new();
    trusted_parts.insert(STYLES_PART.to_owned(), fresh_styles.sig);
    if let Some(sst) = &fresh_sst {
        let mut crc = flate2::Crc::new();
        crc.update(&sst.xml);
        trusted_parts.insert(SST_PART.to_owned(), (crc.sum(), sst.xml.len() as u64));
    }

    // Pre-build shells; sheets >= 32,768 use intra-sheet parallel XML+deflate (`write_sheet_parallel_zip`),
    // while multiple smaller sheets run in parallel across sheets!
    let formula_names = crate::collect_formula_names(wb);
    let formula_names_ref = &formula_names;
    let active_tab = wb.effective_active_sheet();
    let mut shells: Vec<String> = Vec::with_capacity(ordered_sheets.len());
    for (idx, &(_, sheet)) in ordered_sheets.iter().enumerate() {
        shells.push(direct_sheet_shell_xml(sheet, idx == active_tab, formula_names_ref)?);
    }

    let mut parallel_precomp: HashMap<String, PrecompressedEntry> = HashMap::new();
    let mut parallel_parts: HashMap<String, tempfile::TempPath> = HashMap::new();
    let mut large_jobs: Vec<(String, &str, &Sheet, usize)> = Vec::new();
    let mut small_jobs: Vec<(String, &str, &Sheet)> = Vec::new();
    for ((part, sheet), shell) in ordered_sheets.iter().copied().zip(shells.iter()) {
        let est = sheet_estimated_work(sheet);
        if est >= 32_768 {
            large_jobs.push((part.to_owned(), shell.as_str(), sheet, est));
        } else {
            small_jobs.push((part.to_owned(), shell.as_str(), sheet));
        }
    }
    if large_jobs.len() >= 2 {
        large_jobs.sort_unstable_by(|a, b| b.3.cmp(&a.3));
        let is_autosave = super::AUTOSAVE.get();
        let avail = super::save_parallelism(2)
            .min(8);
        let workers = avail.min(large_jobs.len());
        let inner_bands = (avail / large_jobs.len()).max(1);
        let next_job = std::sync::atomic::AtomicUsize::new(0);
        let sst_ref = fresh_sst.as_ref();
        let results: std::sync::Mutex<
            Vec<Result<(usize, Option<(PrecompressedEntry, Option<(u32, u64)>)>)>>,
        > = std::sync::Mutex::new(Vec::with_capacity(large_jobs.len()));
        crate::formula::pool::run_parallel(workers, |_| {
            super::with_autosave_flag(is_autosave, || loop {
                let idx = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((part, shell, sheet, _)) = large_jobs.get(idx) else {
                    break;
                };
                let sheet_sst = sst_ref.map(|s| s.map_for(sheet));
                let one = write_sheet_parallel_zip_bands(
                    part,
                    shell,
                    sheet,
                    sheet_sst,
                    direct_xf,
                    formula_names_ref,
                    inner_bands,
                )
                .map(|opt| (idx, opt));
                results.lock().unwrap().push(one);
            });
        });
        for item in results.into_inner().unwrap() {
            let (idx, opt) = item?;
            let (part, shell, sheet, _) = &large_jobs[idx];
            if let Some((entry, sig)) = opt {
                if let Some(s) = sig {
                    trusted_parts.insert(part.clone(), s);
                }
                parallel_precomp.insert(part.clone(), entry);
            } else {
                small_jobs.push((part.clone(), *shell, *sheet));
            }
        }
    } else if let Some((part, shell, sheet, _)) = large_jobs.pop() {
        let sheet_sst = fresh_sst.as_ref().map(|s| s.map_for(sheet));
        if let Some((entry, sig)) =
            write_sheet_parallel_zip(&part, shell, sheet, sheet_sst, direct_xf, formula_names_ref)?
        {
            if let Some(s) = sig {
                trusted_parts.insert(part.clone(), s);
            }
            parallel_precomp.insert(part, entry);
        } else {
            small_jobs.push((part, shell, sheet));
        }
    }

    if small_jobs.len() >= 2 {
        let workers = super::save_parallelism(2)
            .min(8)
            .min(small_jobs.len());
        let next_job = std::sync::atomic::AtomicUsize::new(0);
        let sst_ref = fresh_sst.as_ref();
        let results: std::sync::Mutex<
            Vec<Result<(String, tempfile::TempPath, Option<(u32, u64)>)>>,
        > = std::sync::Mutex::new(Vec::with_capacity(small_jobs.len()));
        crate::formula::pool::run_parallel(workers, |_| loop {
            let idx = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some((part, shell, sheet)) = small_jobs.get(idx) else {
                break;
            };
            let one = (|| -> Result<(String, tempfile::TempPath, Option<(u32, u64)>)> {
                let (f, tp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
                let mut zw = ZipWriter::new(BufWriter::with_capacity(128 * 1024, f));
                zw.start_file(
                    part.as_str(),
                    SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated)
                        .compression_level(Some(2)),
                )?;
                let mut vw = VerifiedXmlWriter::new(&mut zw);
                write_sheet(
                    &mut vw,
                    shell,
                    sheet,
                    sst_ref.map(|s| s.map_for(sheet)),
                    Some(direct_xf),
                    formula_names_ref,
                )?;
                let sig = vw.finish(Some("worksheet"))?;
                zw.finish()?.flush()?;
                Ok((part.clone(), tp, sig))
            })();
            results.lock().unwrap().push(one);
        });
        for item in results.into_inner().unwrap() {
            let (part, tp, sig) = item?;
            if let Some(s) = sig {
                trusted_parts.insert(part.clone(), s);
            }
            parallel_parts.insert(part, tp);
        }
    }

    let file = File::create(path).with_context(|| format!("创建文件失败 {}", path.display()))?;
    let mut out = ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));
    let meta_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(2));
    out.start_file("[Content_Types].xml", meta_opts)?;
    out.write_all(ct.as_bytes())?;
    out.start_file("_rels/.rels", meta_opts)?;
    out.write_all(root_rels.as_bytes())?;
    out.start_file("xl/workbook.xml", meta_opts)?;
    out.write_all(wb_xml.as_bytes())?;
    out.start_file("xl/_rels/workbook.xml.rels", meta_opts)?;
    out.write_all(wb_rels.as_bytes())?;
    out.start_file(STYLES_PART, meta_opts)?;
    out.write_all(&fresh_styles.xml)?;
    if let Some(sst) = &fresh_sst {
        if sst.xml.len() >= 2 * 1024 * 1024 {
            let _ = write_parallel_deflate_slice(&mut out, SST_PART, 2, Some("sst"), &sst.xml)?;
        } else {
            out.start_file(SST_PART, meta_opts)?;
            out.write_all(&sst.xml)?;
        }
    }
    if dynamic {
        out.start_file(super::dynamic::PART, meta_opts)?;
        out.write_all(super::dynamic::METADATA.as_bytes())?;
    }
    for ((part, sheet), shell) in ordered_sheets.iter().copied().zip(shells.iter()) {
        if let Some(entry) = parallel_precomp.remove(part) {
            entry.write_to(&mut out, part)?;
        } else if let Some(tp) = parallel_parts.remove(part) {
            let mut part_zip = ZipArchive::new(File::open(&tp)?)?;
            out.raw_copy_file(part_zip.by_index_raw(0)?)?;
        } else {
            let sheet_sst = fresh_sst.as_ref().map(|s| s.map_for(sheet));
            out.start_file(part, meta_opts)?;
            let mut vw = VerifiedXmlWriter::new(&mut out);
            write_sheet(&mut vw, shell, sheet, sheet_sst, Some(direct_xf), formula_names_ref)?;
            if let Some(s) = vw.finish(Some("worksheet"))? {
                trusted_parts.insert(part.to_owned(), s);
            }
        }
    }
    if let Some(audit) = &fresh_audit {
        out.start_file("customXml/cellanAudit.xml", meta_opts)?;
        out.write_all(&audit.audit_xml)?;
        out.start_file("customXml/cellanAuditProps.xml", meta_opts)?;
        out.write_all(&audit.props_xml)?;
        out.start_file("customXml/_rels/cellanAudit.xml.rels", meta_opts)?;
        out.write_all(&audit.item_rels_xml)?;
        if !audit.custom_props_xml.is_empty() {
            out.start_file("docProps/custom.xml", meta_opts)?;
            out.write_all(&audit.custom_props_xml)?;
        }
    }
    out.finish()?.flush()?;
    let empty_ncx = std::sync::Arc::new(crate::store::CellStyles::default());
    let rebuilt_non_canonical_xfs = wb
        .sheets
        .iter()
        .map(|s| (s.identity, std::sync::Arc::clone(&empty_ncx)))
        .collect();
    Ok(FreshResult {
        styles: Some(fresh_styles.saved),
        trusted_parts,
        handled_layout_sheets: HashSet::new(),
        handled_filter_sheets: HashSet::new(),
        handled_freeze_sheets: HashSet::new(),
        handled_cf_sheets: HashSet::new(),
        handled_dv_sheets: HashSet::new(),
        handled_audit: true,
        rebuilt_non_canonical_xfs,
        updated_clean_shells: HashMap::new(),
        cell_xfs_preserved: false,
    })
}

pub(super) fn write(
    path: &Path,
    wb: &Workbook,
    selected: &[bool],
    direct_styles: bool,
) -> Result<FreshResult> {
    let targets = crate::patch::sheet_targets(path)?;
    let mut ordered_sheets: Vec<(&str, &Sheet)> = Vec::new();
    let mut sheets = HashMap::new();
    for (sheet, &streamed) in wb.sheets.iter().zip(selected) {
        if streamed {
            let part = targets.get(&sheet.name).context("找不到流式工作表部件")?;
            ensure!(
                sheets.insert(part.as_str(), sheet).is_none(),
                "工作表部件重复"
            );
            ordered_sheets.push((part.as_str(), sheet));
        }
    }
    let mut zip = ZipArchive::new(File::open(path)?)?;
    let dynamic = sheets.values().any(|s| has_dynamic(s));
    ensure!(
        !dynamic || zip.index_for_name(super::dynamic::PART).is_none(),
        "新建模板的元数据部件已占用"
    );
    let fresh_styles = if direct_styles {
        Some(FreshStyles::build(Some(&mut zip), wb, &ordered_sheets)?)
    } else {
        None
    };
    let direct_xf = fresh_styles.as_ref().map(|s| s.sid_to_xf.as_slice());
    let sst_path = crate::package_rels::shared_strings_part(&mut zip)?;
    let sst_part = &*sst_path;
    let fresh_sst = FreshSst::build(Some(&mut zip), sst_part, &ordered_sheets)?;
    let need_sst_decl = fresh_sst.as_ref().is_some_and(|s| !s.existed_in_zip);
    let sst_ref = fresh_sst.as_ref();

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    let mut trusted_parts: HashMap<String, (u32, u64)> = HashMap::new();
    if let Some(st) = &fresh_styles {
        trusted_parts.insert(STYLES_PART.to_owned(), st.sig);
    }
    if let Some(sst) = &fresh_sst
        && sst.modified
    {
        let mut crc = flate2::Crc::new();
        crc.update(&sst.xml);
        trusted_parts.insert(sst_part.to_owned(), (crc.sum(), sst.xml.len() as u64));
    }

    // Use intra-sheet parallel XML+deflate for large sheets (>= 32,768), and sheet-level
    // parallelism for remaining sheets!
    let formula_names = crate::collect_formula_names(wb);
    let formula_names_ref = &formula_names;
    let mut parallel_precomp: HashMap<String, PrecompressedEntry> = HashMap::new();
    let mut parallel_minis: HashMap<String, Vec<u8>> = HashMap::new();
    let mut parallel_parts: HashMap<String, tempfile::TempPath> = HashMap::new();
    let mut small_jobs: Vec<(String, String, &Sheet)> = Vec::new();
    if ordered_sheets.len() >= 2 {
        let mut large_jobs: Vec<(String, String, &Sheet, usize)> = Vec::new();
        for &(part, sheet) in &ordered_sheets {
            let shell = super::read_zip_text(&mut zip, part)?;
            let est = sheet_estimated_work(sheet);
            if direct_xf.is_some() && est >= 32_768 {
                large_jobs.push((part.to_owned(), shell, sheet, est));
            } else {
                small_jobs.push((part.to_owned(), shell, sheet));
            }
        }
        if let Some(dxf) = direct_xf {
            if large_jobs.len() >= 2 {
                large_jobs.sort_unstable_by(|a, b| b.3.cmp(&a.3));
                let is_autosave = super::AUTOSAVE.get();
                let avail = super::save_parallelism(2)
                    .min(16);
                let workers = avail.min(large_jobs.len());
                let inner_bands = if is_autosave {
                    (avail / large_jobs.len()).max(1)
                } else {
                    (avail / large_jobs.len()).max(2)
                };
                let next_job = std::sync::atomic::AtomicUsize::new(0);
                let results: std::sync::Mutex<
                    Vec<Result<(usize, Option<(PrecompressedEntry, Option<(u32, u64)>)>)>>,
                > = std::sync::Mutex::new(Vec::with_capacity(large_jobs.len()));
                crate::formula::pool::run_parallel(workers, |_| {
                    super::with_autosave_flag(is_autosave, || loop {
                        let idx = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some((part, shell, sheet, _)) = large_jobs.get(idx) else {
                            break;
                        };
                        let one = write_sheet_parallel_zip_bands(
                            part,
                            shell,
                            sheet,
                            sst_ref.map(|s| s.map_for(sheet)),
                            dxf,
                            formula_names_ref,
                            inner_bands,
                        )
                        .map(|opt| (idx, opt));
                        results.lock().unwrap().push(one);
                    });
                });
                let mut outcomes: Vec<Option<(PrecompressedEntry, Option<(u32, u64)>)>> =
                    (0..large_jobs.len()).map(|_| None).collect();
                for item in results.into_inner().unwrap() {
                    let (idx, opt) = item?;
                    outcomes[idx] = opt;
                }
                for ((part, shell, sheet, _), opt) in large_jobs.into_iter().zip(outcomes) {
                    if let Some((entry, sig)) = opt {
                        if let Some(s) = sig {
                            trusted_parts.insert(part.clone(), s);
                        }
                        parallel_precomp.insert(part, entry);
                    } else {
                        small_jobs.push((part, shell, sheet));
                    }
                }
            } else if let Some((part, shell, sheet, _)) = large_jobs.pop() {
                if let Some((entry, sig)) = write_sheet_parallel_zip(
                    &part,
                    &shell,
                    sheet,
                    sst_ref.map(|s| s.map_for(sheet)),
                    dxf,
                    formula_names_ref,
                )? {
                    if let Some(s) = sig {
                        trusted_parts.insert(part.clone(), s);
                    }
                    parallel_precomp.insert(part, entry);
                } else {
                    small_jobs.push((part, shell, sheet));
                }
            }
        }
    }
    if small_jobs.len() >= 2 {
        enum SmallOut {
            Mem(Vec<u8>),
            File(tempfile::TempPath),
        }
        let workers = super::save_parallelism(2)
            .min(16)
            .min(small_jobs.len());
        let next_job = std::sync::atomic::AtomicUsize::new(0);
        let results: std::sync::Mutex<
            Vec<Result<(String, SmallOut, Option<(u32, u64)>)>>,
        > = std::sync::Mutex::new(Vec::with_capacity(small_jobs.len()));
        crate::formula::pool::run_parallel(workers, |_| loop {
            let idx = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some((part, shell, sheet)) = small_jobs.get(idx) else {
                break;
            };
            let one = (|| -> Result<(String, SmallOut, Option<(u32, u64)>)> {
                if sheet_estimated_work(sheet) < 131_072 {
                    let mut cur = std::io::Cursor::new(Vec::with_capacity(
                        (sheet.len().saturating_mul(24)).clamp(1024, 512 * 1024),
                    ));
                    let sig = {
                        let mut zw = ZipWriter::new(&mut cur);
                        zw.start_file(
                            part.as_str(),
                            SimpleFileOptions::default()
                                .compression_method(CompressionMethod::Deflated)
                                .compression_level(Some(2)),
                        )?;
                        let mut vw = VerifiedXmlWriter::new(&mut zw);
                        write_sheet(
                            &mut vw,
                            shell,
                            sheet,
                            sst_ref.map(|s| s.map_for(sheet)),
                            direct_xf,
                            formula_names_ref,
                        )?;
                        let sig = vw.finish(Some("worksheet"))?;
                        zw.finish()?;
                        sig
                    };
                    Ok((part.clone(), SmallOut::Mem(cur.into_inner()), sig))
                } else {
                    let (f, tp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
                    let mut zw = ZipWriter::new(BufWriter::with_capacity(128 * 1024, f));
                    zw.start_file(
                        part.as_str(),
                        SimpleFileOptions::default()
                            .compression_method(CompressionMethod::Deflated)
                            .compression_level(Some(2)),
                    )?;
                    let mut vw = VerifiedXmlWriter::new(&mut zw);
                    write_sheet(
                        &mut vw,
                        shell,
                        sheet,
                        sst_ref.map(|s| s.map_for(sheet)),
                        direct_xf,
                        formula_names_ref,
                    )?;
                    let sig = vw.finish(Some("worksheet"))?;
                    zw.finish()?.flush()?;
                    Ok((part.clone(), SmallOut::File(tp), sig))
                }
            })();
            results.lock().unwrap().push(one);
        });
        for item in results.into_inner().unwrap() {
            let (part, out_part, sig) = item?;
            if let Some(s) = sig {
                trusted_parts.insert(part.clone(), s);
            }
            match out_part {
                SmallOut::Mem(mini) => {
                    parallel_minis.insert(part, mini);
                }
                SmallOut::File(tp) => {
                    parallel_parts.insert(part, tp);
                }
            }
        }
    }

    let (file, temp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
    let mut out = ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));
    let mut wrote_styles = false;
    for i in 0..zip.len() {
        let part = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
        if let Some(sheet) = sheets.remove(part.as_str()) {
            if let Some(entry) = parallel_precomp.remove(&part) {
                entry.write_to(&mut out, &part)?;
            } else if let Some(mini) = parallel_minis.remove(&part) {
                let mut mini_zip = ZipArchive::new(std::io::Cursor::new(mini))?;
                out.raw_copy_file(mini_zip.by_index_raw(0)?)?;
            } else if let Some(tp) = parallel_parts.remove(&part) {
                let mut part_zip = ZipArchive::new(File::open(&tp)?)?;
                out.raw_copy_file(part_zip.by_index_raw(0)?)?;
            } else {
                let shell = super::read_zip_text(&mut zip, &part)?;
                let sheet_sst = sst_ref.map(|s| s.map_for(sheet));
                if let Some(dxf) = direct_xf
                    && let Some((entry, sig)) =
                        write_sheet_parallel_zip(&part, &shell, sheet, sheet_sst, dxf, formula_names_ref)?
                {
                    entry.write_to(&mut out, &part)?;
                    if let Some(s) = sig {
                        trusted_parts.insert(part, s);
                    }
                } else {
                    out.start_file(
                        &part,
                        SimpleFileOptions::default()
                            .compression_method(CompressionMethod::Deflated)
                            .compression_level(Some(2)),
                    )?;
                    let mut vw = VerifiedXmlWriter::new(&mut out);
                    write_sheet(&mut vw, &shell, sheet, sheet_sst, direct_xf, formula_names_ref)?;
                    if let Some(s) = vw.finish(Some("worksheet"))? {
                        trusted_parts.insert(part, s);
                    }
                }
            }
        } else if part == STYLES_PART && fresh_styles.is_some() {
            let st = fresh_styles.as_ref().unwrap();
            out.start_file(
                STYLES_PART,
                SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .compression_level(Some(2)),
            )?;
            out.write_all(&st.xml)?;
            wrote_styles = true;
        } else if part == sst_part && fresh_sst.as_ref().is_some_and(|s| s.modified) {
            let sst = fresh_sst.as_ref().unwrap();
            if sst.xml.len() >= 2 * 1024 * 1024 {
                let _ = write_parallel_deflate_slice(&mut out, sst_part, 2, Some("sst"), &sst.xml)?;
            } else {
                out.start_file(
                    sst_part,
                    SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated)
                        .compression_level(Some(2)),
                )?;
                out.write_all(&sst.xml)?;
            }
        } else if (dynamic || need_sst_decl)
            && matches!(part.as_str(), super::dynamic::RELS | super::dynamic::TYPES)
        {
            let mut xml = super::read_zip_text(&mut zip, &part)?;
            if dynamic {
                super::dynamic::declare(&mut xml, &part)?;
            }
            if need_sst_decl {
                declare_sst(&mut xml, &part)?;
            }
            out.start_file(
                part,
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )?;
            out.write_all(xml.as_bytes())?;
        } else {
            let raw = zip.by_index_raw(i)?;
            if !wb.load_incomplete && (raw.size() == 0 || raw.compressed_size() > 0) {
                trusted_parts.insert(part, (raw.crc32(), raw.size()));
            }
            out.raw_copy_file(raw)?;
        }
    }
    ensure!(sheets.is_empty(), "缺少流式工作表部件");
    if let Some(st) = &fresh_styles {
        ensure!(wrote_styles, "新建模板缺少样式表部件");
        let _ = st;
    }
    if let Some(sst) = &fresh_sst
        && !sst.existed_in_zip
    {
        out.start_file(
            sst_part,
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(2)),
        )?;
        out.write_all(&sst.xml)?;
    }
    if dynamic {
        out.start_file(
            super::dynamic::PART,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )?;
        out.write_all(super::dynamic::METADATA.as_bytes())?;
    }
    out.finish()?.flush()?;
    drop(zip);
    crate::patch::persist_staged(temp, path)?;
    let empty_ncx = std::sync::Arc::new(crate::store::CellStyles::default());
    let rebuilt_non_canonical_xfs = if fresh_styles.is_some() {
        wb.sheets
            .iter()
            .zip(selected)
            .filter_map(|(s, &sel)| sel.then(|| (s.identity, std::sync::Arc::clone(&empty_ncx))))
            .collect()
    } else {
        HashMap::new()
    };
    Ok(FreshResult {
        styles: fresh_styles.map(|s| s.saved),
        trusted_parts,
        handled_layout_sheets: HashSet::new(),
        handled_filter_sheets: HashSet::new(),
        handled_freeze_sheets: HashSet::new(),
        handled_cf_sheets: HashSet::new(),
        handled_dv_sheets: HashSet::new(),
        handled_audit: false,
        rebuilt_non_canonical_xfs,
        updated_clean_shells: HashMap::new(),
        cell_xfs_preserved: false,
    })
}

struct ScannedBaseSheet {
    root_open_tag: String,
    root_qname: String,
    prefix: String,
    header_end: usize,
    data_open_end: Option<usize>,
    foreign_rows: Vec<(u32, std::ops::Range<usize>)>,
    footer_start: usize,
    root_was_empty: bool,
    orig_row_tags: BTreeMap<u32, String>,
    orig_row_xf: HashMap<u32, u16>,
    orig_cell_xf: HashMap<CellRef, u16>,
    group_formulas: HashMap<CellRef, String>,
}

fn scan_base_sheet(xml: &str, need_cell_xf: bool) -> Result<ScannedBaseSheet> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut depth = 0usize;
    let mut root_open_tag = String::new();
    let mut root_qname = String::new();
    let mut prefix = String::new();
    let mut root_was_empty = false;
    let mut data_start: Option<usize> = None;
    let mut data_open_end = None;
    let mut foreign_rows = Vec::new();
    let mut grid = super::sheets::WorksheetGrid::default();
    let mut data_end: Option<usize> = None;
    let mut in_sheet_data = false;
    let mut cur_row: Option<u32> = None;
    let mut next_row: u32 = 0;
    let mut next_col: u32 = 0;
    let mut orig_row_tags: BTreeMap<u32, String> = BTreeMap::new();
    let mut orig_row_xf: HashMap<u32, u16> = HashMap::new();
    let mut orig_cell_xf: HashMap<CellRef, u16> = HashMap::new();
    let mut group_formulas = HashMap::new();
    // Read original cell addresses for formulas on sheets that use grouping.
    let has_groups = xml_contains_group_function(xml);
    let mut cur_cell = None;

    loop {
        let start = reader.buffer_position() as usize;
        let ev = reader.read_event()?;
        let end = reader.buffer_position() as usize;
        match ev {
            quick_xml::events::Event::Start(ref e) | quick_xml::events::Event::Empty(ref e) => {
                let empty = matches!(ev, quick_xml::events::Event::Empty(_));
                if depth == 0 {
                    ensure!(
                        e.local_name().as_ref() == "worksheet",
                        "基准工作表根节点无效"
                    );
                    grid.set_root(e)?;
                    root_qname = e.name().as_ref().to_owned();
                    prefix = root_qname
                        .split_once(':')
                        .map(|(p, _)| format!("{p}:"))
                        .unwrap_or_default();
                    let raw = &xml[start..end];
                    if empty {
                        root_was_empty = true;
                        let stem = raw.strip_suffix("/>").unwrap_or(raw);
                        root_open_tag = format!("{stem}>");
                        data_start = Some(end);
                        data_end = Some(end);
                    } else {
                        root_open_tag = raw.to_owned();
                        depth = 1;
                    }
                } else if depth == 1 {
                    if e.local_name().as_ref() == "sheetData" && grid.open(e, empty)? {
                        ensure!(data_start.is_none(), "重复的 sheetData");
                        data_start = Some(start);
                        data_open_end = Some(end);
                        if empty {
                            data_end = Some(end);
                        } else {
                            in_sheet_data = true;
                            depth = 2;
                        }
                    } else if !empty {
                        depth = 2;
                    }
                } else if in_sheet_data && depth == 2 && e.local_name().as_ref() == "row" {
                    if !grid.native_row(&xml.as_bytes()[start..end], e.name().as_ref().len())? {
                        if !empty {
                            reader.read_to_end(e.name())?;
                        }
                        foreign_rows.push((next_row, start..reader.buffer_position() as usize));
                        continue;
                    }
                    let mut explicit_r: Option<u32> = None;
                    let mut row_s: Option<u16> = None;
                    let mut has_extra_attr = false;
                    let mut has_spans = false;
                    for a in e.attributes().flatten() {
                        match a.key.as_ref() {
                            "r" => {
                                if let Ok(v) = a.value.parse::<u32>()
                                    && let Some(idx) = v.checked_sub(1)
                                {
                                    explicit_r = Some(idx);
                                }
                            }
                            "spans" => {
                                has_spans = true;
                            }
                            "s" => {
                                has_extra_attr = true;
                                if let Ok(v) = a.value.parse::<u16>() {
                                    row_s = Some(v);
                                }
                            }
                            _ => {
                                has_extra_attr = true;
                            }
                        }
                    }
                    let row_idx = explicit_r.unwrap_or(next_row);
                    next_row = row_idx.saturating_add(1);
                    next_col = 0;
                    if let Some(xf) = row_s {
                        orig_row_xf.insert(row_idx, xf);
                    }
                    if has_extra_attr {
                        let raw = &xml[start..end];
                        let clean = if has_spans || explicit_r.is_none() {
                            crate::patch::layout_xml::rebuilt_row_open(
                                raw, explicit_r.is_none().then_some(row_idx),
                            )?
                        } else if let Some(stem) = raw.strip_suffix("/>") {
                            format!("{stem}>")
                        } else {
                            raw.to_owned()
                        };
                        orig_row_tags.insert(row_idx, clean);
                    }
                    if !empty {
                        cur_row = Some(row_idx);
                        depth = 3;
                    }
                } else if in_sheet_data && depth == 3 && e.local_name().as_ref() == "c" {
                    if need_cell_xf || has_groups {
                        let mut parsed_ref: Option<(u32, u32)> = None;
                        let mut cell_s: Option<u16> = None;
                        for a in e.attributes().flatten() {
                            match a.key.as_ref() {
                                "r" => {
                                    parsed_ref = crate::sparse::parse_ref(&a.value);
                                }
                                "s" => {
                                    if let Ok(v) = a.value.parse::<u16>() {
                                        cell_s = Some(v);
                                    }
                                }
                                _ => {}
                            }
                        }
                        let (r, c) = match parsed_ref {
                            Some((r, c)) => {
                                next_col = c.saturating_add(1);
                                (r, c)
                            }
                            None => {
                                let r = cur_row.unwrap_or(0);
                                let c = next_col;
                                next_col = c.saturating_add(1);
                                (r, c)
                            }
                        };
                        let key = CellRef::new(r, c);
                        cur_cell = Some(key);
                        if need_cell_xf && let Some(xf) = cell_s {
                            orig_cell_xf.insert(key, xf);
                        }
                    }
                    if !empty {
                        depth = 4;
                    }
                } else if has_groups && in_sheet_data && depth == 4 && !empty && e.local_name().as_ref() == "f" {
                    let body = reader.read_text(e.name())?;
                    if xml_contains_group_function(&body) && let Some(key) = cur_cell {
                        group_formulas.insert(key, quick_xml::escape::unescape(&body)?.into_owned());
                    }
                } else if !empty {
                    depth += 1;
                }
            }
            quick_xml::events::Event::End(_) => {
                depth = depth.checked_sub(1).context("基准工作表标签不匹配")?;
                if in_sheet_data && depth == 1 {
                    grid.close();
                    data_end = Some(end);
                    in_sheet_data = false;
                } else if depth == 2 {
                    cur_row = None;
                }
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }

    ensure!(!root_qname.is_empty(), "基准工作表缺少根元素");
    let (header_end, footer_start) = match (data_start, data_end) {
        (Some(s), Some(e)) => (s, e),
        _ => {
            // Malformed worksheet without <sheetData>: insert before </worksheet>.
            let close = xml
                .rfind(&format!("</{root_qname}>"))
                .context("基准工作表缺少闭合标签")?;
            (close, close)
        }
    };

    Ok(ScannedBaseSheet {
        root_open_tag,
        root_qname,
        prefix,
        header_end,
        data_open_end,
        foreign_rows,
        footer_start,
        root_was_empty,
        orig_row_tags,
        orig_row_xf,
        orig_cell_xf,
        group_formulas,
    })
}

pub(super) fn xml_contains_group_function(xml: &str) -> bool {
    // Scan only identifiers immediately preceding a call, including mixed case.
    xml.match_indices('(').any(|(i, _)| {
        let prefix = xml[..i].trim_end().as_bytes();
        [b"GROUPBY".as_slice(), b"PIVOTBY"].iter()
            .any(|name| prefix.get(prefix.len().saturating_sub(name.len())..)
                .is_some_and(|s| s.eq_ignore_ascii_case(name)))
    })
}

fn collect_orig_col_xfs(
    header: &str,
    root_qname: &str,
    wanted_cols: &crate::model::AxisStyles,
) -> HashMap<u32, u16> {
    let mut out = HashMap::new();
    if wanted_cols.is_empty() {
        return out;
    }
    let closed = format!("{header}</{root_qname}>");
    let Ok(doc) = roxmltree::Document::parse(&closed) else {
        return out;
    };
    let root = doc.root_element();
    for cols in root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "cols")
    {
        for col in cols
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "col")
        {
            let (Some(min_s), Some(max_s), Some(st_s)) = (
                col.unqualified_attr("min"),
                col.unqualified_attr("max"),
                col.unqualified_attr("style"),
            ) else {
                continue;
            };
            let (Ok(min1), Ok(max1), Ok(xf)) = (
                min_s.parse::<u32>(),
                max_s.parse::<u32>(),
                st_s.parse::<u16>(),
            ) else {
                continue;
            };
            if min1 == 0 || min1 > max1 {
                continue;
            }
            let lo = min1 - 1;
            let hi = max1.min(crate::sync::MAX_COLS) - 1;
            for span in wanted_cols.spans_in_range(lo, hi) {
                for c in span.start..=span.end {
                    out.insert(c, xf);
                }
            }
        }
    }
    out
}

/// Remove every non-zero `style="..."` attribute on `<col>` elements in `header`.
/// Required whenever `xl/styles.xml` is compacted or no longer matches the source
/// worksheet's original XF table, because `<col style="N"/>` entries whose original
/// `N` mapped to default style `sid == 0` on load are absent from `sheet.col_styles`
/// and would otherwise survive with out-of-bounds XF indices.
fn strip_nonzero_col_styles_in_header(header: &str, root_qname: &str) -> Result<(String, bool)> {
    let closed = format!("{header}</{root_qname}>");
    let doc = roxmltree::Document::parse(&closed)?;
    let root = doc.root_element();
    let named = |n: roxmltree::Node, local: &str| {
        n.is_element()
            && n.tag_name().name() == local
            && n.tag_name().namespace() == root.tag_name().namespace()
    };
    let mut removals: Vec<Range<usize>> = Vec::new();
    for cols in root.children().filter(|n| named(*n, "cols")) {
        for col in cols.children().filter(|n| named(*n, "col")) {
            if let Some(attr) = col.unqualified_attr_node("style") {
                if attr.value().trim() != "0" {
                    let mut r = attr.range();
                    if r.start > 0 && header.as_bytes()[r.start - 1].is_ascii_whitespace() {
                        r.start -= 1;
                    }
                    removals.push(r);
                }
            }
        }
    }
    if removals.is_empty() {
        return Ok((header.to_owned(), false));
    }
    removals.sort_by_key(|r| (r.start, r.end));
    let mut out = String::with_capacity(header.len());
    let mut last = 0usize;
    for r in removals {
        ensure!(last <= r.start && r.end <= header.len(), "列样式剥离区间重叠");
        out.push_str(&header[last..r.start]);
        last = r.end;
    }
    out.push_str(&header[last..]);
    Ok((out, true))
}

/// Drop `<col min="..." max="..."/>` entries that became completely attribute-less
/// after stripping stale column styles (and drop empty `<cols>` containers so OOXML
/// schema `minOccurs="1"` on `<cols>` is always upheld).
fn prune_empty_cols_in_header(header: &str, root_qname: &str) -> Result<String> {
    let closed = format!("{header}</{root_qname}>");
    let doc = roxmltree::Document::parse(&closed)?;
    let root = doc.root_element();
    let named = |n: roxmltree::Node, local: &str| {
        n.is_element()
            && n.tag_name().name() == local
            && n.tag_name().namespace() == root.tag_name().namespace()
    };
    let mut removals: Vec<Range<usize>> = Vec::new();
    for cols in root.children().filter(|n| named(*n, "cols")) {
        let mut col_removals = Vec::new();
        let mut kept_any = false;
        for col in cols.children().filter(|n| named(*n, "col")) {
            let is_bare = !col.has_children()
                && col
                    .attributes()
                    .all(|a| a.namespace().is_none() && matches!(a.name(), "min" | "max"));
            if is_bare {
                col_removals.push(col.range());
            } else {
                kept_any = true;
            }
        }
        if !kept_any
            && !col_removals.is_empty()
            && cols.children().all(|n| !n.is_element() || named(n, "col"))
        {
            removals.push(cols.range());
        } else {
            removals.extend(col_removals);
        }
    }
    if removals.is_empty() {
        return Ok(header.to_owned());
    }
    removals.sort_by_key(|r| (r.start, r.end));
    let mut out = String::with_capacity(header.len());
    let mut last = 0usize;
    for r in removals {
        ensure!(last <= r.start && r.end <= header.len(), "空列定义清理区间重叠");
        out.push_str(&header[last..r.start]);
        last = r.end;
    }
    out.push_str(&header[last..]);
    Ok(out)
}

fn row_tag_has_non_r_attrs(open_tag: &str) -> bool {
    let mut r = quick_xml::Reader::from_str(open_tag);
    if let Ok(
        quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e),
    ) = r.read_event()
    {
        return e
            .attributes()
            .flatten()
            .any(|a| !matches!(a.key.as_ref(), "r" | "spans"));
    }
    false
}

pub(super) fn verify_xml_document(bytes: &[u8], expected_root: Option<&str>) -> bool {
    let mut check = XmlCheckState::new_document();
    check.feed(bytes);
    check.finish_document(expected_root)
}

pub(super) fn patch_footer_with(
    root_open_tag: &str,
    footer: &str,
    prefix: &str,
    f: impl FnOnce(&str) -> Result<String>,
) -> Result<Option<String>> {
    let sentinel = format!("{root_open_tag}<{prefix}sheetData/>");
    let wrapped = format!("{sentinel}{footer}");
    let updated = f(&wrapped)?;
    Ok(updated.strip_prefix(&sentinel).map(str::to_owned))
}

struct ParallelRebuildOutput {
    entry: PrecompressedEntry,
    sig: Option<(u32, u64)>,
    handled_layout: bool,
    handled_filter: bool,
    handled_freeze: bool,
    handled_cf: bool,
    handled_dv: bool,
    shell: std::sync::Arc<str>,
    direct_xf: Vec<Option<u16>>,
    canonical_xf: Vec<Option<u16>>,
    style_unchanged: Vec<bool>,
    use_orig_xf_ctx: bool,
}

#[allow(clippy::too_many_arguments)]
fn try_parallel_rebuild_from_clean_shell(
    part: &str,
    wb: &Workbook,
    sheet: &Sheet,
    sst: Option<SheetSstLookup<'_>>,
    cm_index: Option<u32>,
    formula_names: &crate::FormulaNames,
    precomputed_cf_xml: Option<&str>,
    style_appender: &mut Option<StyleAppender>,
    base_styles_xml: &mut Option<String>,
) -> Result<Option<ParallelRebuildOutput>> {
    if sheet.source_part.as_deref() != Some(part)
        || sheet.source_needs_dom_repair
        || !sheet.arrays.is_empty()
        || !sheet.declared_dynamic_formulas.is_empty()
        || !sheet.spilled.is_empty()
        || !sheet.rich.is_empty()
        || has_dynamic(sheet)
        || sheet_estimated_work(sheet) < 32_768
    {
        return Ok(None);
    }
    let Some(src) = sheet.source_cells.as_ref() else {
        return Ok(None);
    };
    let Some(cached_shell) = src.clean_shell() else {
        return Ok(None);
    };
    if sheet.has_formulas()
        && sheet.formula_cells().any(|(_, c)| {
            c.formula_ref().is_some_and(|fr| {
                let probe: &str = match fr {
                    crate::store::FormulaRef::Arc(a) => a.as_ref(),
                    crate::store::FormulaRef::Shared { template, .. } => template.master_arc().as_ref(),
                };
                xml_contains_group_function(probe)
            })
        })
    {
        return Ok(None);
    }

    // Parse root tag + split `<{prefix}sheetData/>` out of the small cached shell (~2 KB).
    let trimmed = cached_shell.trim_start_matches('\u{feff}').trim_start();
    let after_decl = if let Some(rest) = trimmed.strip_prefix("<?xml") {
        let Some(end_decl) = rest.find("?>") else {
            return Ok(None);
        };
        rest[end_decl + 2..].trim_start()
    } else {
        trimmed
    };
    let Some(after_lt) = after_decl.strip_prefix('<') else {
        return Ok(None);
    };
    let Some(name_end) = after_lt
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
    else {
        return Ok(None);
    };
    let root_qname = &after_lt[..name_end];
    let prefix_owned = match root_qname.split_once(':') {
        Some((p, "worksheet")) if !p.is_empty() => format!("{p}:"),
        None if root_qname == "worksheet" => String::new(),
        _ => return Ok(None),
    };
    let prefix = prefix_owned.as_str();
    let Some(root_gt) = crate::patch::open_tag_end(after_decl, 0) else {
        return Ok(None);
    };
    if after_decl.as_bytes()[root_gt.saturating_sub(1)] == b'/' {
        return Ok(None);
    }
    let root_open_tag = &after_decl[..=root_gt];
    let sd_empty = format!("<{prefix}sheetData/>");
    let Some(sd_pos) = super::delta::placeholder_offset(cached_shell, &sd_empty) else {
        return Ok(None);
    };

    // Resolve direct_xf + optional OrigXfContext (zero decompression of 100MB base XML!).
    let n_styles = wb.styles.len().max(1);
    let mut direct_xf: Vec<Option<u16>> = vec![None; n_styles];
    direct_xf[0] = Some(0);
    let mut canonical_xf_vec: Vec<Option<u16>> = Vec::new();
    let mut style_unchanged_vec: Vec<bool> = Vec::new();
    let mut use_orig_xf_ctx = false;

    let has_any_styles = !sheet.styles.is_empty()
        || !sheet.row_styles.is_empty()
        || !sheet.col_styles.is_empty()
        || !src.base_styles().is_empty()
        || !src.row_styles.is_empty()
        || !src.col_styles.is_empty();

    let resolve_new_xf = |sid: u16,
                              appender: &mut Option<StyleAppender>,
                              base_styles: &mut Option<String>|
     -> Result<u16> {
        if let Some(xf) = src.existing_xf(sid, &wb.styles) {
            return Ok(xf);
        }
        if appender.is_none() {
            let xml = base_styles
                .take()
                .unwrap_or_else(|| minimal_styles_xml().to_owned());
            *appender = Some(StyleAppender::new(xml)?);
        }
        appender.as_mut().unwrap().intern_style(wb, sid)
    };

    if has_any_styles {
        let Some(map) = src.style_map_ref() else {
            return Ok(None);
        };
        if src.non_canonical_xfs().is_some() {
            // Allow `derived_from` when `non_canonical_xfs` is available: untouched cells retain
            // their exact on-disk XF via `OrigXfContext` (`nc_page`/`canonical_xf`), while any
            // changed/shifted cells intern a clean canonical XF via `StyleAppender`. Only decline
            // if a style used by this sheet has an `origin_only` ambiguity or a derived axis style.
            let axis_blocked = sheet
                .row_styles
                .span_style_ids()
                .chain(sheet.col_styles.span_style_ids())
                .any(|sid| map.is_derived(sid) || map.origin_only_conflicts_with(sid));
            if axis_blocked {
                return Ok(None);
            }
            for sid in 0..n_styles as u16 {
                if !map.origin_only_conflicts_with(sid)
                    && let Some(xf) = src.existing_xf(sid, &wb.styles)
                {
                    direct_xf[usize::from(sid)] = Some(xf);
                }
            }
            canonical_xf_vec.resize(n_styles, None);
            style_unchanged_vec.resize(n_styles, false);
            for sid in 0..n_styles as u16 {
                let unch = src.style_unchanged(sid, &wb.styles)
                    && !map.origin_only_conflicts_with(sid);
                style_unchanged_vec[usize::from(sid)] = unch;
                canonical_xf_vec[usize::from(sid)] =
                    unch.then(|| map.canonical_xf(sid, &wb.styles)).flatten();
            }
            if !map.has_only_direct_map() {
                for (_, &sid) in sheet.styles.iter() {
                    if map.origin_only_conflicts_with(sid) {
                        return Ok(None);
                    }
                }
            }
            use_orig_xf_ctx = true;
            // Only intern `direct_xf[sid]` for style IDs that can actually take the changed/new path.
            let cells_may_need_direct =
                sheet.styles != *src.base_styles() || !sheet.style_edits.is_empty();
            let mut need_direct = vec![false; n_styles];
            for sid in sheet
                .row_styles
                .span_style_ids()
                .chain(sheet.col_styles.span_style_ids())
            {
                let idx = usize::from(sid);
                if idx < n_styles && direct_xf[idx].is_none() {
                    need_direct[idx] = true;
                }
            }
            if cells_may_need_direct {
                for (_, &sid) in sheet.styles.iter() {
                    let idx = usize::from(sid);
                    if idx < n_styles && direct_xf[idx].is_none() {
                        need_direct[idx] = true;
                    }
                }
            }
            for sid in 1..n_styles as u16 {
                if need_direct[usize::from(sid)] {
                    direct_xf[usize::from(sid)] =
                        Some(resolve_new_xf(sid, style_appender, base_styles_xml)?);
                }
            }
            direct_xf[0] = Some(0);
        } else {
            if !map.has_only_direct_map() || map.has_ambiguous_entries() {
                return Ok(None);
            }
            for sid in 0..n_styles as u16 {
                if let Some(xf) = src.existing_xf(sid, &wb.styles) {
                    direct_xf[usize::from(sid)] = Some(xf);
                }
            }
            let mut need_direct = vec![false; n_styles];
            for sid in sheet
                .row_styles
                .span_style_ids()
                .chain(sheet.col_styles.span_style_ids())
            {
                let idx = usize::from(sid);
                if idx < n_styles && direct_xf[idx].is_none() {
                    need_direct[idx] = true;
                }
            }
            for (_, &sid) in sheet.styles.iter() {
                let idx = usize::from(sid);
                if idx < n_styles && direct_xf[idx].is_none() {
                    need_direct[idx] = true;
                }
            }
            for sid in 1..n_styles as u16 {
                if need_direct[usize::from(sid)] {
                    direct_xf[usize::from(sid)] =
                        Some(resolve_new_xf(sid, style_appender, base_styles_xml)?);
                }
            }
            direct_xf[0] = Some(0);
        }
    }

    let mut header = cached_shell[..sd_pos].to_owned();
    let mut footer = cached_shell[sd_pos + sd_empty.len()..].to_owned();

    let handled_layout = sheet.layout_dirty;
    let mut layout_cols = if handled_layout {
        let layout = crate::patch::layout_xml::Changes::diff_from_sheet(sheet, &src.layout);
        if let Some(height) = layout.default_height {
            header = crate::patch::layout_xml::set_default_height(&header, root_qname, height)?;
        }
        layout.cols
    } else {
        BTreeMap::new()
    };
    if sheet.col_styles_dirty {
        header = crate::patch::layout_xml::repair_column_bounds(&header)?;
        header = crate::patch::layout_xml::strip_col_children(&header)?;
        let orig_col_xf = collect_orig_col_xfs(&header, root_qname, &sheet.col_styles);
        let mut col_updates: BTreeMap<u32, Option<u16>> = BTreeMap::new();
        for &c in src.col_styles.keys() {
            if !sheet.col_styles.contains_key(&c) {
                col_updates.insert(c, None);
            }
        }
        for (&c, &sid) in &sheet.col_styles {
            let unchanged = src.col_styles.get(&c) == Some(&sid)
                && src.style_unchanged(sid, &wb.styles);
            if !(unchanged && orig_col_xf.contains_key(&c)) {
                let xf = direct_xf
                    .get(usize::from(sid))
                    .copied()
                    .flatten()
                    .unwrap_or(0);
                col_updates.insert(c, Some(xf));
            }
        }
        crate::patch::layout_xml::merge_column_styles(&mut layout_cols, &col_updates);
    }
    if !layout_cols.is_empty() {
        header = crate::patch::layout_xml::apply_header_root(&header, root_qname, &layout_cols)?;
    }

    header = update_dimension_in_header(&header, root_qname, sheet_styled_bounds(sheet));

    let mut handled_freeze = false;
    if sheet.freeze_dirty {
        let sentinel = format!("{sd_empty}</{root_qname}>");
        let wrapped = format!("{header}{sentinel}");
        let updated = crate::patch::try_set_freeze_xml(&wrapped, sheet.freeze)?;
        if let Some(stripped) = updated.strip_suffix(&sentinel) {
            header = stripped.to_owned();
            handled_freeze = true;
        }
    }

    if sheet.merges_dirty {
        footer = patch_merge_cells(root_open_tag, &footer, &sheet.merges, prefix);
    }

    let has_color_filter = super::worksheet_filter(sheet).is_some_and(|f| f.has_any_color_filter());
    let handled_filter = sheet.filter_dirty && !has_color_filter;
    if handled_filter {
        let af_xml = super::filter_xml_for_sheet(sheet);
        footer = patch_auto_filter(root_open_tag, &footer, &af_xml, prefix);
    }
    let mut handled_cf = false;
    if let Some(cf_xml) = precomputed_cf_xml
        && let Some(next_footer) = patch_footer_with(root_open_tag, &footer, prefix, |xml| {
            crate::patch::try_insert_cf(xml, cf_xml)
        })?
    {
        footer = next_footer;
        handled_cf = true;
    }
    let mut handled_dv = false;
    if sheet.dv_dirty {
        let dv_xml = crate::patch::dv_xml_with_tables(&sheet.dv, formula_names);
        if let Some(next_footer) = patch_footer_with(root_open_tag, &footer, prefix, |xml| {
            crate::patch::try_insert_dv(xml, &dv_xml)
        })? {
            footer = next_footer;
            handled_dv = true;
        }
    }

    let mut shell = String::with_capacity(header.len() + sd_empty.len() + footer.len());
    shell.push_str(&header);
    shell.push_str(&sd_empty);
    shell.push_str(&footer);

    let orig_xf_ctx = if use_orig_xf_ctx {
        Some(OrigXfContext {
            base_styles: src.base_styles(),
            non_canonical_xfs: src.non_canonical_xfs().unwrap(),
            canonical_xf: &canonical_xf_vec,
            style_unchanged: &style_unchanged_vec,
            style_edits: &sheet.style_edits,
            xf_overrides: None,
        })
    } else {
        None
    };

    let Some((entry, sig)) = write_sheet_parallel_zip_bands_with_orig_xf(
        part,
        &shell,
        sheet,
        sst,
        &direct_xf,
        orig_xf_ctx.as_ref(),
        formula_names,
        16,
        cm_index,
        false,
    )?
    else {
        return Ok(None);
    };

    Ok(Some(ParallelRebuildOutput {
        entry,
        sig,
        handled_layout,
        handled_filter,
        handled_freeze,
        handled_cf,
        handled_dv,
        shell: std::sync::Arc::from(shell),
        direct_xf,
        canonical_xf: canonical_xf_vec,
        style_unchanged: style_unchanged_vec,
        use_orig_xf_ctx,
    }))
}

struct RebuiltSheetMeta {
    handled_layout: bool,
    handled_filter: bool,
    handled_cf: bool,
    handled_dv: bool,
    written_non_canon: Vec<(CellRef, u16, u16)>,
}

#[allow(clippy::too_many_arguments)]
fn write_rebuilt_sheet(
    mut out: impl Write,
    base_xml: &str,
    part: &str,
    wb: &Workbook,
    sheet: &Sheet,
    sst: Option<SheetSstLookup<'_>>,
    cm_index: Option<u32>,
    formula_names: &crate::FormulaNames,
    precomputed_cf_xml: Option<&str>,
    base_style_map: Option<&super::delta::StyleMap>,
    base_style_sig: Option<(u32, u64)>,
    compacted_sid_to_xf: Option<&[Option<u16>]>,
    named_xfs: Option<&[u16]>,
    style_state: &std::sync::Mutex<(Option<StyleAppender>, Option<String>)>,
) -> Result<RebuiltSheetMeta> {
    let compacting_styles = compacted_sid_to_xf.is_some();
    let src = sheet
        .source_cells
        .as_ref()
        .filter(|_| sheet.source_part.as_deref() == Some(part));
    let style_src = src.filter(|s| {
        !compacting_styles && base_style_map.is_some() && s.style_part_sig() == base_style_sig
    });
    let need_cell_xf = named_xfs.is_some() || style_src.is_some_and(|s| {
        (!sheet.styles.is_empty()
            || sheet.styles_dirty
            || !sheet.style_edits.is_empty()
            || !s.base_styles().is_empty())
            && s.style_map_ref().is_none_or(|m| m.has_ambiguous_entries())
    });
    let scanned = scan_base_sheet(base_xml, need_cell_xf)?;
    let prefix = scanned.prefix.as_str();
    let is_new_sheet = sheet.source_part.is_none();
    if named_xfs.is_some() && style_src.is_none() && !is_new_sheet {
        ensure!(
            scanned
                .orig_cell_xf
                .values()
                .chain(scanned.orig_row_xf.values())
                .all(|v| *v == 0)
                && !base_xml[..scanned.header_end].contains("style="),
            "无法确认表「{}」的样式来源，请重新打开后再清理",
            sheet.name
        );
    }

    let mut resolve_new_xf = |sid: u16| -> Result<u16> {
        if let Some(table) = compacted_sid_to_xf {
            return Ok(table.get(usize::from(sid)).copied().flatten().unwrap_or(0));
        }
        if let Some(xf) = style_src.and_then(|s| s.existing_xf(sid, &wb.styles)) {
            return mapped_xf(named_xfs, xf);
        }
        let mut guard = style_state.lock().unwrap();
        if guard.0.is_none() {
            let xml = guard
                .1
                .take()
                .unwrap_or_else(|| minimal_styles_xml().to_owned());
            guard.0 = Some(StyleAppender::new(xml)?);
        }
        guard.0.as_mut().unwrap().intern_style(wb, sid)
    };

    let mut header = if scanned.root_was_empty {
        scanned.root_open_tag.clone()
    } else {
        base_xml[..scanned.header_end].to_owned()
    };
    let mut footer = if scanned.root_was_empty {
        format!("</{}>", scanned.root_qname)
    } else {
        base_xml[scanned.footer_start..].to_owned()
    };

    let need_col_repair = sheet.source_needs_dom_repair
        || sheet.col_styles_dirty
        || (style_src.is_none() && header.contains("cols"));
    if need_col_repair {
        header = crate::patch::layout_xml::repair_column_bounds(&header)?;
        header = crate::patch::layout_xml::strip_col_children(&header)?;
    }

    let stripped_stale_col_styles = if style_src.is_none() {
        let (next_header, stripped) = strip_nonzero_col_styles_in_header(&header, &scanned.root_qname)?;
        header = next_header;
        stripped
    } else {
        false
    };

    if let Some(indices) = named_xfs
        && style_src.is_some()
    {
        header = map_column_xfs(&header, &scanned.root_qname, indices)?;
    }
    let orig_col_xf = if style_src.is_some() {
        collect_orig_col_xfs(&header, &scanned.root_qname, &sheet.col_styles)
    } else {
        HashMap::new()
    };
    let mut col_xf_map: HashMap<u32, u16> = HashMap::with_capacity(sheet.col_styles.len());
    let mut col_updates: BTreeMap<u32, Option<u16>> = BTreeMap::new();
    let update_cols = sheet.col_styles_dirty
        || (is_new_sheet && !sheet.col_styles.is_empty())
        || (style_src.is_none() && !sheet.col_styles.is_empty());
    if update_cols && style_src.is_some() && let Some(s) = src {
        for &c in s.col_styles.keys() {
            if !sheet.col_styles.contains_key(&c) {
                col_updates.insert(c, None);
            }
        }
    }
    for (&c, &sid) in &sheet.col_styles {
        let unchanged = style_src.is_some_and(|s| {
            !sheet.col_styles_dirty
                || (s.col_styles.get(&c) == Some(&sid) && s.style_unchanged(sid, &wb.styles))
        });
        let xf = if unchanged && let Some(&raw) = orig_col_xf.get(&c) {
            raw
        } else {
            let resolved = resolve_new_xf(sid)?;
            if update_cols {
                col_updates.insert(c, Some(resolved));
            }
            resolved
        };
        col_xf_map.insert(c, xf);
    }

    let has_color_filter = super::worksheet_filter(sheet).is_some_and(|f| f.has_any_color_filter());
    let handled_filter = sheet.filter_dirty && !has_color_filter;
    let handled_layout = sheet.layout_dirty;
    let mut layout_changes = if handled_layout || handled_filter {
        if let Some(s) = src {
            crate::patch::layout_xml::Changes::diff_from_sheet(sheet, &s.layout)
        } else {
            crate::patch::layout_xml::Changes::from_sheet(sheet, None)
        }
    } else {
        crate::patch::layout_xml::Changes::default()
    };
    if let Some(height) = layout_changes.default_height {
        header =
            crate::patch::layout_xml::set_default_height(&header, &scanned.root_qname, height)?;
    }
    crate::patch::layout_xml::merge_column_styles(&mut layout_changes.cols, &col_updates);
    if !layout_changes.cols.is_empty() {
        header = crate::patch::layout_xml::apply_header_root(
            &header,
            &scanned.root_qname,
            &layout_changes.cols,
        )?;
    }
    if stripped_stale_col_styles {
        header = prune_empty_cols_in_header(&header, &scanned.root_qname)?;
    }

    let bounds = sheet_styled_bounds(sheet);
    header = update_dimension_in_header(&header, &scanned.root_qname, bounds);

    if sheet.merges_dirty || (is_new_sheet && !sheet.merges.is_empty()) {
        footer = patch_merge_cells(&scanned.root_open_tag, &footer, &sheet.merges, prefix);
    }
    if handled_filter {
        let af_xml = super::filter_xml_for_sheet(sheet);
        footer = patch_auto_filter(&scanned.root_open_tag, &footer, &af_xml, prefix);
    }
    let mut handled_cf = false;
    if let Some(cf_xml) = precomputed_cf_xml
        && let Some(next_footer) = patch_footer_with(&scanned.root_open_tag, &footer, prefix, |xml| {
            crate::patch::try_insert_cf(xml, cf_xml)
        })?
    {
        footer = next_footer;
        handled_cf = true;
    }
    let mut handled_dv = false;
    if sheet.dv_dirty {
        let dv_xml = crate::patch::dv_xml_with_tables(&sheet.dv, formula_names);
        if let Some(next_footer) = patch_footer_with(&scanned.root_open_tag, &footer, prefix, |xml| {
            crate::patch::try_insert_dv(xml, &dv_xml)
        })? {
            footer = next_footer;
            handled_dv = true;
        }
    }
    let mut written_non_canon: Vec<(CellRef, u16, u16)> = Vec::new();
    let base_canon_vec: Vec<Option<u16>> = if let Some(map) = base_style_map {
        let n = wb.styles.len().max(1);
        let mut v = vec![None; n];
        v[0] = Some(0);
        for sid in 1..n as u16 {
            v[usize::from(sid)] = map.canonical_xf(sid, &wb.styles);
        }
        v
    } else {
        Vec::new()
    };

    // Resolve row_styles XFs up front.
    let mut row_xf_map: BTreeMap<u32, u16> = BTreeMap::new();
    for (&r, &sid) in &sheet.row_styles {
        let unchanged = style_src.is_some_and(|s| {
            !sheet.row_styles_dirty
                || (s.row_styles.get(&r) == Some(&sid) && s.style_unchanged(sid, &wb.styles))
        });
        let xf = if unchanged && let Some(&raw) = scanned.orig_row_xf.get(&r) {
            mapped_xf(named_xfs, raw)?
        } else {
            resolve_new_xf(sid)?
        };
        row_xf_map.insert(r, xf);
    }

    let arrays = valid_arrays_map(sheet);
    let omitted = omitted_spills(sheet, &arrays, cm_index);
    let shared_plan = SharedFormulaPlan::build(sheet, &arrays);

    const FLUSH_AT: usize = 128 * 1024;
    let mut buf: Vec<u8> = Vec::with_capacity(FLUSH_AT + 16 * 1024);
    buf.extend_from_slice(header.as_bytes());
    // The worksheet prefix is for the surrounding shell. Preserve sheetData's
    // original bindings and use its own verified prefix for newly generated rows.
    let prefix = if let Some(end) = scanned.data_open_end {
        let raw = &base_xml[scanned.header_end..end];
        if let Some(stem) = raw.strip_suffix("/>") {
            buf.extend_from_slice(stem.as_bytes());
            buf.push(b'>');
        } else {
            buf.extend_from_slice(raw.as_bytes());
        }
        crate::xml_scope::tag_prefix(raw)
    } else {
        write!(buf, "<{prefix}sheetData>")?;
        prefix
    };

    let mut foreign = scanned.foreign_rows.into_iter().peekable();
    let mut orig_rows = scanned.orig_row_tags.into_iter().peekable();
    let mut style_rows = row_xf_map.iter().peekable();
    let mut layout_rows = layout_changes.rows.into_iter().peekable();
    let mut cell_iter = sheet.iter_with_styles().peekable();
    let row_qname = format!("{prefix}row");

    loop {
        let cell_r = cell_iter.peek().map_or(u32::MAX, |(k, _, _)| k.row);
        let style_r = style_rows.peek().map_or(u32::MAX, |&(&r, _)| r);
        let orig_r = orig_rows.peek().map_or(u32::MAX, |&(r, _)| r);
        let layout_r = layout_rows.peek().map_or(u32::MAX, |&(r, _)| r);
        let r = cell_r.min(style_r).min(orig_r).min(layout_r);
        while let Some((_, span)) = foreign.next_if(|(before, _)| *before <= r) {
            out.write_all(&buf)?;
            buf.clear();
            out.write_all(&base_xml.as_bytes()[span])?;
        }
        if r == u32::MAX {
            break;
        }
        let has_cells = r == cell_r;
        let row_xf = if r == style_r {
            let (_, &xf) = style_rows.next().unwrap();
            Some(xf)
        } else {
            None
        };
        let orig_tag = if r == orig_r {
            Some(orig_rows.next().unwrap().1)
        } else {
            None
        };
        let layout_ch = if r == layout_r {
            Some(layout_rows.next().unwrap().1)
        } else {
            None
        };

        // Determine row opening tag (preserving original ht/hidden/outline/vendor attrs).
        let mut open_tag = if let Some(tag) = orig_tag {
            if let Some(xf) = row_xf {
                if !compacting_styles && scanned.orig_row_xf.get(&r) == Some(&xf) && !sheet.row_styles_dirty {
                    Some(tag)
                } else {
                    Some(crate::patch::layout_xml::styled_row(&tag, Some(xf))?)
                }
            } else if scanned.orig_row_xf.contains_key(&r) {
                let stripped = crate::patch::layout_xml::styled_row(&tag, None)?;
                if has_cells || row_tag_has_non_r_attrs(&stripped) {
                    Some(stripped)
                } else {
                    None
                }
            } else if wb.save_compaction.sheets && !has_cells && !row_tag_has_non_r_attrs(&tag) {
                None
            } else {
                Some(tag)
            }
        } else if let Some(xf) = row_xf {
            Some(format!(
                "<{prefix}row r=\"{}\" s=\"{xf}\" customFormat=\"1\">",
                r + 1
            ))
        } else if has_cells {
            Some(format!("<{prefix}row r=\"{}\">", r + 1))
        } else {
            None
        };

        if let Some(ch) = layout_ch {
            open_tag = if let Some(tag) = open_tag {
                let updated = crate::patch::layout_xml::update_row_tag(&tag, &ch)?;
                if has_cells || row_tag_has_non_r_attrs(&updated) {
                    Some(updated)
                } else {
                    None
                }
            } else if ch.needs_record() {
                Some(crate::patch::layout_xml::new_row_record(&row_qname, r, &ch)?)
            } else {
                None
            };
        }

        let Some(open_tag) = open_tag else {
            continue;
        };

        if !has_cells {
            if open_tag.ends_with("/>") {
                buf.extend_from_slice(open_tag.as_bytes());
            } else if let Some(stem) = open_tag.strip_suffix('>') {
                buf.extend_from_slice(stem.as_bytes());
                buf.extend_from_slice(b"/>");
            } else {
                buf.extend_from_slice(open_tag.as_bytes());
                write!(buf, "</{}>", crate::xml_scope::tag_qname(&open_tag))?;
            }
            if buf.len() >= FLUSH_AT {
                out.write_all(&buf)?;
                buf.clear();
            }
            continue;
        }

        // Write cells for row `r` into a row buffer so empty rows (e.g. only skipped spills)
        // don't emit unwanted empty `<row>` tags unless row metadata requires them.
        let row_mark = buf.len();
        buf.extend_from_slice(open_tag.as_bytes());
        let body_mark = buf.len();
        // Local declarations may shadow both the root and the grid prefix.
        let row_name = crate::xml_scope::tag_qname(&open_tag);
        let cell_prefix = row_name.strip_suffix("row").context("工作表行标签无效")?;

        while let Some((key, cell, explicit)) = cell_iter.next_if(|(k, _, _)| k.row == r) {
            let row_styled = row_xf_map.contains_key(&r);
            let col_styled = col_xf_map.contains_key(&key.col);
            let resolve_cell_xf = |explicit: Option<u16>,
                                   resolve_new: &mut dyn FnMut(u16) -> Result<u16>|
             -> Result<Option<u16>> {
                if let Some(sid) = explicit {
                    let unchanged = !sheet.style_edits.contains(&key)
                        && style_src.is_some_and(|s| {
                            s.base_styles().get(&key).copied() == Some(sid)
                                && s.style_unchanged(sid, &wb.styles)
                        });
                    if unchanged {
                        if let Some(&raw) = scanned.orig_cell_xf.get(&key) {
                            return Ok(Some(mapped_xf(named_xfs, raw)?));
                        }
                        if sid == 0 {
                            return Ok((row_styled || col_styled).then_some(0));
                        }
                    }
                    if sid == 0 {
                        return Ok((row_styled || col_styled).then_some(0));
                    }
                    Ok(Some(resolve_new(sid)?))
                } else {
                    Ok(row_xf_map
                        .get(&r)
                        .copied()
                        .or_else(|| col_xf_map.get(&key.col).copied()))
                }
            };

            let cell = cell.filter(|_| !omitted.contains(&key));
            if let Some(cell) = cell {
                let xf = resolve_cell_xf(explicit, &mut resolve_new_xf)?;
                if let Some(sid) = explicit
                    && !base_canon_vec.is_empty()
                {
                    let raw = xf.unwrap_or(0);
                    let canon = base_canon_vec.get(usize::from(sid)).copied().flatten();
                    if canon != Some(raw) {
                        written_non_canon.push((key, sid, raw));
                    }
                }
                write_value_buf(
                    &mut buf, sheet, &arrays, sst, key, cell, xf, cell_prefix, cm_index, shared_plan.as_ref(), &formula_names,
                    scanned.group_formulas.get(&key).map(String::as_str),
                )?;
            } else if let Some(sid) = explicit {
                let keep_raw_blank = !sheet.style_edits.contains(&key)
                    && scanned.orig_cell_xf.get(&key).is_some_and(|&x| x != 0)
                    && style_src.is_some_and(|s| {
                        s.base_styles().get(&key).copied() == Some(sid)
                            && s.style_unchanged(sid, &wb.styles)
                    });
                if sid != 0 || row_styled || col_styled || keep_raw_blank {
                    if let Some(xf) = resolve_cell_xf(Some(sid), &mut resolve_new_xf)? {
                        if !base_canon_vec.is_empty() {
                            let canon = base_canon_vec.get(usize::from(sid)).copied().flatten();
                            if canon != Some(xf) {
                                written_non_canon.push((key, sid, xf));
                            }
                        }
                        write_styled_blank_buf(&mut buf, key, xf, cell_prefix);
                    }
                }
            }
        }

        if buf.len() == body_mark && row_xf.is_none() && !row_tag_has_non_r_attrs(&open_tag) {
            buf.truncate(row_mark);
        } else {
            write!(buf, "</{row_name}>")?;
        }
        if buf.len() >= FLUSH_AT {
            out.write_all(&buf)?;
            buf.clear();
        }
    }

    write!(buf, "</{prefix}sheetData>")?;
    buf.extend_from_slice(footer.as_bytes());
    out.write_all(&buf)?;
    out.flush()?;
    Ok(RebuiltSheetMeta {
        handled_layout,
        handled_filter,
        handled_cf,
        handled_dv,
        written_non_canon,
    })
}

/// Pure native streaming repackager for existing OOXML workbooks when `xlsx_delta`
/// cannot handle the edit in-place (e.g., sheet add/delete/rename/reorder, complex style
/// changes, structural row/col shifts, notes/merges/rich edits, etc.).
///
/// - Bucket 1 (untouched sheets): O(1) `raw_copy_file` directly from `base`.
/// - Bucket 2 (reusable grid with value/cache edits): streaming `stage_grid_edits`.
/// - Bucket 3 (dirty/new sheets): full native streaming rebuild preserving base
///   non-`<sheetData>` header/footer, row attributes, unchanged raw XFs, `StyleAppender`,
///   and existing SST indices `0..N-1`.
pub(super) fn rebuild_from_base(
    base: &Path,
    target: &Path,
    wb: &Workbook,
) -> Result<FreshResult> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let staging_dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut zip = ZipArchive::new(File::open(base).with_context(|| {
        format!("打开保存基准失败 {}", base.display())
    })?)?;
    let wb_xml_orig = super::read_zip_text(&mut zip, "xl/workbook.xml")?;
    let wb_rels_orig = super::read_zip_text(&mut zip, "xl/_rels/workbook.xml.rels")?;
    let targets = crate::patch::sheet_targets_xml(Some(&wb_xml_orig), Some(&wb_rels_orig));
    let sst_path = crate::package_rels::shared_strings(&zip, &crate::package_rels::list(&wb_rels_orig))?;
    let sst_part = &*sst_path;

    enum SheetBucket {
        RawCopy,
        StagedGrid(tempfile::NamedTempFile),
        Rebuild,
    }

    let formula_names = crate::collect_formula_names(wb);
    let compact_styles = wb.save_compaction.styles;
    let compact_sheets = wb.save_compaction.sheets;
    let mut buckets: HashMap<String, SheetBucket> = HashMap::with_capacity(wb.sheets.len());
    let mut rebuild_ordered: Vec<(String, &Sheet)> = Vec::new();
    let mut all_ordered: Vec<(String, &Sheet)> = Vec::with_capacity(wb.sheets.len());
    let mut any_cell_or_struct_change = wb.names_dirty
        || crate::workbook_names_need_table_rewrite(wb, &formula_names)
        || targets.len() != wb.sheets.len();

    for sheet in &wb.sheets {
        let part = targets
            .get(&sheet.name)
            .with_context(|| format!("基准包缺少工作表部件: {}", sheet.name))?
            .clone();
        all_ordered.push((part.clone(), sheet));
        let same_part = sheet.source_part.as_deref() == Some(part.as_str());
        if same_part && let Some(src) = &sheet.source_cells {
            ensure!(&*src.sst_part == sst_part, "共享字符串表的归属已变化，请重新打开工作簿");
        }
        let needs_table_rewrite = crate::sheet_cells_need_table_rewrite(sheet, &formula_names);
        if !same_part || sheet.cell_data_needs_save() || needs_table_rewrite {
            any_cell_or_struct_change = true;
        }
        let grid_style_meta_clean = !compact_styles
            && !(compact_sheets && sheet.layout_dirty)
            && !sheet.styles_dirty
            && !sheet.row_styles_dirty
            && !sheet.col_styles_dirty
            && sheet.style_edits.is_empty()
            && !sheet.merges_dirty
            && !sheet.rich_dirty;

        if same_part && grid_style_meta_clean && !sheet.cell_data_needs_save() && !needs_table_rewrite {
            buckets.insert(part, SheetBucket::RawCopy);
            continue;
        }

        if same_part
            && grid_style_meta_clean
            && !needs_table_rewrite
            && !sheet.source_needs_dom_repair
            && let Some(src) = sheet.source_cells.as_ref()
            && src.reusable_grid(&mut zip, &part, sheet)
            && let Some(staged) =
                src.stage_grid_edits(&mut zip, &part, sheet, &wb.styles, staging_dir)?
        {
            buckets.insert(part, SheetBucket::StagedGrid(staged));
            continue;
        }

        rebuild_ordered.push((part.clone(), sheet));
        buckets.insert(part, SheetBucket::Rebuild);
    }

    // Determine dynamic array metadata handling (check both standard xl/metadata.xml
    // and relationship-resolved paths like xl/metadata1.xml). When an existing metadata
    // part carries only XLRICHVALUE (e.g. #CALC! / cell images) without XLDAPR, inject
    // XLDAPR in-place instead of dropping dynamic metadata.
    let linked_meta_part = super::dynamic::part_path_from_rels(&wb_rels_orig);
    let existing_meta_part = linked_meta_part.clone().or_else(|| {
        (zip.index_for_name(super::dynamic::PART).is_some())
            .then(|| super::dynamic::PART.to_owned())
    });
    let any_rebuilt_dynamic = rebuild_ordered.iter().any(|(_, s)| has_dynamic(s));
    let mut patched_meta_part: Option<(String, Vec<u8>)> = None;
    let mut declare_existing_meta_rel = false;
    let (cm_index, create_metadata) = if let Some(meta_part) = existing_meta_part {
        if let Some(cm) = super::dynamic::editable(&mut zip) {
            (Some(cm), false)
        } else if any_rebuilt_dynamic
            && let Ok(mut meta_xml) = super::read_zip_text(&mut zip, &meta_part)
            && let Ok(cm) = super::dynamic::ensure_dynamic_metadata(&mut meta_xml)
        {
            declare_existing_meta_rel = meta_part == super::dynamic::PART
                && linked_meta_part.is_none();
            patched_meta_part = Some((meta_part, meta_xml.into_bytes()));
            (Some(cm), false)
        } else {
            (None, false)
        }
    } else if any_rebuilt_dynamic {
        (Some(1), true)
    } else {
        (None, false)
    };

    // Build incremental SST ONLY for Bucket 3 rebuilt sheets (existing 0..N-1 preserved!).
    let rebuild_refs: Vec<(&str, &Sheet)> = rebuild_ordered
        .iter()
        .map(|(p, s)| (p.as_str(), *s))
        .collect();
    let fresh_sst = FreshSst::build(Some(&mut zip), sst_part, &rebuild_refs)?;
    let need_sst_decl = fresh_sst.as_ref().is_some_and(|s| !s.existed_in_zip);
    let sst_ref = fresh_sst.as_ref();

    // Prepare optional calcChain invalidation + date1904 update on xl/workbook.xml.
    let mut extra_parts: HashMap<String, Vec<u8>> = HashMap::new();
    let mut deleted_parts: HashSet<String> = HashSet::new();
    if let Some((part, bytes)) = patched_meta_part {
        extra_parts.insert(part, bytes);
    }
    if any_cell_or_struct_change {
        let (chain_parts, removed) = match super::delta::invalidate_chain(&mut zip, wb.calc_manual)? {
            Some(pair) => pair,
            None => super::structure::force_invalidate_calc_chain(&mut zip, wb.calc_manual)?,
        };
        extra_parts.extend(chain_parts);
        deleted_parts.extend(removed);
    }

    let current_wb_xml = match extra_parts.get("xl/workbook.xml") {
        Some(b) => String::from_utf8(b.clone())?,
        None => wb_xml_orig,
    };
    let dated_wb_xml = crate::patch::set_date1904(&current_wb_xml, wb.date_system.is_1904());
    if dated_wb_xml != current_wb_xml {
        extra_parts.insert("xl/workbook.xml".to_owned(), dated_wb_xml.into_bytes());
    }

    if create_metadata || declare_existing_meta_rel || need_sst_decl {
        for meta_part in [super::dynamic::RELS, super::dynamic::TYPES] {
            if zip.index_for_name(meta_part).is_some() {
                let mut xml = match extra_parts.remove(meta_part) {
                    Some(b) => String::from_utf8(b)?,
                    None => super::read_zip_text(&mut zip, meta_part)?,
                };
                if create_metadata || declare_existing_meta_rel {
                    let _ = super::dynamic::declare(&mut xml, meta_part);
                }
                if need_sst_decl {
                    declare_sst(&mut xml, meta_part)?;
                }
                extra_parts.insert(meta_part.to_owned(), xml.into_bytes());
            }
        }
    }

    let mut audit_new_parts: HashMap<String, Vec<u8>> = HashMap::new();
    let handled_audit = crate::audit::plan_zip_audit_patch(
        &mut zip,
        wb,
        &mut extra_parts,
        &mut audit_new_parts,
        &mut deleted_parts,
    )?;

    let styles_existed = zip.index_for_name(STYLES_PART).is_some();
    let base_style_sig = super::delta::signature(&mut zip, STYLES_PART);
    let existing_styles = if compact_styles && styles_existed {
        Some(super::read_zip_text(&mut zip, STYLES_PART)?)
    } else {
        None
    };
    let named = existing_styles
        .as_deref()
        .map(compact_named_xfs)
        .transpose()?
        .flatten();
    let named_xfs = named.as_ref().map(|n| n.indices.as_slice());
    let compacted_fresh_styles: Option<FreshStyles> = if compact_styles && named.is_none() {
        let all_refs: Vec<(&str, &Sheet)> =
            all_ordered.iter().map(|(p, s)| (p.as_str(), *s)).collect();
        Some(FreshStyles::build_from_template(Some(&mut zip), wb, &all_refs, existing_styles)?)
    } else { None };
    let mut base_style_map: Option<std::sync::Arc<super::delta::StyleMap>> = if compacted_fresh_styles.is_some() {
        None
    } else {
        base_style_sig.and_then(|sig| {
            wb.sheets.iter().find_map(|s| {
                let sc = s.source_cells.as_ref()?;
                (sc.style_part_sig() == Some(sig))
                    .then(|| sc.style_map_arc())
                    .flatten()
            })
        })
    };
    if let (Some(indices),Some(map)) = (named_xfs,&base_style_map) {
        base_style_map = Some(map.remap_cell_xfs(indices)?);
    }
    let mut base_styles_xml = if let Some(named) = &named {
        Some(named.xml.clone())
    } else if styles_existed && !rebuild_ordered.is_empty() && !compact_styles {
        Some(super::read_zip_text(&mut zip, STYLES_PART)?)
    } else {
        None
    };
    let mut style_appender: Option<StyleAppender> = None;

    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    // Pre-write rebuilt sheets into single-entry ZIPs so style_appender finishes
    // BEFORE we emit xl/styles.xml (which can appear before sheets in the base ZIP!).
    #[allow(dead_code)]
    enum RebuiltZip {
        File(tempfile::TempPath),
        Mem(Vec<u8>),
        Precomp(PrecompressedEntry),
    }
    // Precompute CF XML for rebuilt sheets whose DXFs already exist in `xl/styles.xml`
    // (100% true on `InsertRows` / `DeleteRows`, avoiding post-rebuild `apply_cf_patch`!).
    let mut precomputed_cf_xml: HashMap<u64, String> = HashMap::new();
    if let Some(s_xml) = base_styles_xml.as_deref()
        && rebuild_ordered.iter().any(|(_, s)| s.cf_dirty)
    {
        let theme = crate::style_theme::load(base, &[]);
        let base_dxfs = crate::cf::parse_dxfs_with_theme(s_xml, &theme);
        for &(_, sheet) in &rebuild_ordered {
            if !sheet.cf_dirty {
                continue;
            }
            let mut map = Vec::with_capacity(sheet.cf.dxfs.len());
            let mut all_present = true;
            for (i, d) in sheet.cf.dxfs.iter().enumerate() {
                if base_dxfs.get(i) == Some(d) {
                    map.push(i);
                } else if let Some(pos) = base_dxfs.iter().position(|x| x == d) {
                    map.push(pos);
                } else {
                    all_present = false;
                    break;
                }
            }
            if !all_present {
                continue;
            }
            let identity = map.iter().enumerate().all(|(i, &m)| i == m);
            let cf_xml = if identity {
                crate::patch::cf_blocks_xml_with_tables(&sheet.cf.blocks, &formula_names)
            } else {
                let mut remapped = sheet.cf.blocks.clone();
                for blk in &mut remapped {
                    for rule in &mut blk.rules {
                        rule.kind.remap_dxf(&map);
                    }
                }
                crate::patch::cf_blocks_xml_with_tables(&remapped, &formula_names)
            };
            precomputed_cf_xml.insert(sheet.identity, cf_xml);
        }
    }
    let mut rebuilt_zips: HashMap<String, RebuiltZip> =
        HashMap::with_capacity(rebuild_ordered.len());
    let mut trusted_parts: HashMap<String, (u32, u64)> = HashMap::new();
    let mut handled_layout_sheets: HashSet<u64> = HashSet::new();
    let mut handled_filter_sheets: HashSet<u64> = HashSet::new();
    let mut handled_freeze_sheets: HashSet<u64> = HashSet::new();
    let mut handled_cf_sheets: HashSet<u64> = HashSet::new();
    let mut handled_dv_sheets: HashSet<u64> = HashSet::new();
    let mut updated_clean_shells: HashMap<u64, ((u32, u64), std::sync::Arc<str>)> = HashMap::new();
    let mut parallel_ncx_inputs: Vec<(&Sheet, ParallelRebuildOutput)> = Vec::new();
    let mut fallback_ncx_inputs: Vec<(u64, Vec<(CellRef, u16, u16)>)> = Vec::new();
    let mut fallback_jobs: Vec<(String, &Sheet)> = Vec::new();
    for (part, sheet) in rebuild_ordered {
        if !compact_styles
            && !compact_sheets
            && let Some(sc) = sheet.source_cells.as_ref()
            && sc.clean_shell().is_some()
            && sc.style_part_sig() == base_style_sig
            && super::delta::signature(&mut zip, &part) == Some(sc.trusted_signatures().0)
            && let Some(out) = try_parallel_rebuild_from_clean_shell(
            &part,
            wb,
            sheet,
            sst_ref.map(|s| s.map_for(sheet)),
            cm_index,
            &formula_names,
            precomputed_cf_xml.get(&sheet.identity).map(String::as_str),
            &mut style_appender,
            &mut base_styles_xml,
        )? {
            if let Some(sig) = out.sig {
                trusted_parts.insert(part.clone(), sig);
                updated_clean_shells.insert(sheet.identity, (sig, std::sync::Arc::clone(&out.shell)));
            }
            if out.handled_layout {
                handled_layout_sheets.insert(sheet.identity);
            }
            if out.handled_filter {
                handled_filter_sheets.insert(sheet.identity);
            }
            if out.handled_freeze {
                handled_freeze_sheets.insert(sheet.identity);
            }
            if out.handled_cf {
                handled_cf_sheets.insert(sheet.identity);
            }
            if out.handled_dv {
                handled_dv_sheets.insert(sheet.identity);
            }
            let entry = PrecompressedEntry {
                crc: out.entry.crc,
                uncompressed_size: out.entry.uncompressed_size,
                chunks: out.entry.chunks,
            };
            rebuilt_zips.insert(part, RebuiltZip::Precomp(entry));
            parallel_ncx_inputs.push((
                sheet,
                ParallelRebuildOutput {
                    entry: PrecompressedEntry {
                        crc: 0,
                        uncompressed_size: 0,
                        chunks: Vec::new(),
                    },
                    sig: out.sig,
                    handled_layout: out.handled_layout,
                    handled_filter: out.handled_filter,
                    handled_freeze: out.handled_freeze,
                    handled_cf: out.handled_cf,
                    handled_dv: out.handled_dv,
                    shell: out.shell,
                    direct_xf: out.direct_xf,
                    canonical_xf: out.canonical_xf,
                    style_unchanged: out.style_unchanged,
                    use_orig_xf_ctx: out.use_orig_xf_ctx,
                },
            ));
            continue;
        }
        fallback_jobs.push((part, sheet));
    }

    let is_autosave = super::AUTOSAVE.get();
    let allow_nested_parallel_deflate = if is_autosave {
        fallback_jobs.len() <= 1
    } else {
        fallback_jobs.len() <= 2
    };
    let style_state = std::sync::Mutex::new((style_appender, base_styles_xml));
    let precomputed_cf_ref = &precomputed_cf_xml;
    let base_style_map_ref = base_style_map.as_deref();
    let compacted_sid_to_xf = compacted_fresh_styles
        .as_ref()
        .map(|fs| fs.sid_to_xf.as_slice());
    let build_one_fallback = |part: &str,
                              sheet: &Sheet,
                              base_xml: &str|
     -> Result<(RebuiltZip, Option<(u32, u64)>, RebuiltSheetMeta)> {
        let est = sheet_estimated_work(sheet);
        let cf_for_sheet = precomputed_cf_ref.get(&sheet.identity).map(String::as_str);
        let mut meta = RebuiltSheetMeta {
            handled_layout: false,
            handled_filter: false,
            handled_cf: false,
            handled_dv: false,
            written_non_canon: Vec::new(),
        };
        if allow_nested_parallel_deflate && (est >= 32_768 || base_xml.len() >= 1024 * 1024) {
            let mut cur = std::io::Cursor::new(Vec::with_capacity(
                (base_xml.len() / 6).clamp(8192, 4 * 1024 * 1024),
            ));
            let sig = {
                let mut zw = ZipWriter::new(&mut cur);
                let s = write_parallel_deflate_entry_hinted(
                    &mut zw,
                    part,
                    2,
                    Some("worksheet"),
                    Some(base_xml.len() as u64),
                    None,
                    |w| {
                        meta = write_rebuilt_sheet(
                            w,
                            base_xml,
                            part,
                            wb,
                            sheet,
                            sst_ref.map(|s| s.map_for(sheet)),
                            cm_index,
                            &formula_names,
                            cf_for_sheet,
                            base_style_map_ref,
                            base_style_sig,
                            compacted_sid_to_xf,
                            named_xfs,
                            &style_state,
                        )?;
                        Ok(true)
                    },
                )?
                .flatten();
                zw.finish()?;
                s
            };
            Ok((RebuiltZip::Mem(cur.into_inner()), sig, meta))
        } else {
            let mut cur = std::io::Cursor::new(Vec::with_capacity(
                (base_xml.len() / 5).clamp(1024, 512 * 1024),
            ));
            let sig = {
                let mut zw = ZipWriter::new(&mut cur);
                zw.start_file(
                    part,
                    SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated)
                        .compression_level(Some(2)),
                )?;
                let mut vw = VerifiedXmlWriter::new(&mut zw);
                meta = write_rebuilt_sheet(
                    &mut vw,
                    base_xml,
                    part,
                    wb,
                    sheet,
                    sst_ref.map(|s| s.map_for(sheet)),
                    cm_index,
                    &formula_names,
                    cf_for_sheet,
                    base_style_map_ref,
                    base_style_sig,
                    compacted_sid_to_xf,
                    named_xfs,
                    &style_state,
                )?;
                let s = vw.finish(Some("worksheet"))?;
                zw.finish()?;
                s
            };
            Ok((RebuiltZip::Mem(cur.into_inner()), sig, meta))
        }
    };

    if fallback_jobs.len() >= 2 {
        // Sort largest sheets first for optimal parallel load balance across cores.
        fallback_jobs.sort_unstable_by(|a, b| {
            sheet_estimated_work(b.1).cmp(&sheet_estimated_work(a.1))
        });
        let base_archive = super::sheets::ArchiveBytes::open(base)?;
        let base_slice = base_archive.as_slice();
        let workers = super::save_parallelism(2)
            .min(16)
            .min(fallback_jobs.len());
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let jobs_ref = &fallback_jobs;
        let build_ref = &build_one_fallback;
        let out_slots: Vec<
            std::sync::Mutex<Option<Result<(String, u64, RebuiltZip, Option<(u32, u64)>, RebuiltSheetMeta)>>>,
        > = (0..fallback_jobs.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();
        crate::formula::pool::run_parallel(workers, |_| {
            super::with_autosave_flag(is_autosave, || {
            let mut local_zip = match ZipArchive::new(std::io::Cursor::new(base_slice)) {
                Ok(z) => z,
                Err(e) => {
                    let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx < out_slots.len() {
                        *out_slots[idx].lock().unwrap() = Some(Err(anyhow::Error::from(e)));
                    }
                    return;
                }
            };
            loop {
                let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((part, sheet)) = jobs_ref.get(idx) else {
                    break;
                };
                let one = (|| -> Result<(String, u64, RebuiltZip, Option<(u32, u64)>, RebuiltSheetMeta)> {
                    let mut entry = local_zip
                        .by_name(part)
                        .with_context(|| format!("读取基准工作表失败: {part}"))?;
                    let raw = crate::fixups::read_zip_entry_limited(
                        &mut entry,
                        crate::fixups::MAX_SHEET_PART_BYTES,
                    )?;
                    let base_xml = super::patch_xml_text(&raw, part)?;
                    let (rz, sig, meta) = build_ref(part, sheet, &base_xml)?;
                    Ok((part.clone(), sheet.identity, rz, sig, meta))
                })();
                *out_slots[idx].lock().unwrap() = Some(one);
            }
            });
        });
        for slot in out_slots {
            if let Some(res) = slot.into_inner().unwrap() {
                let (part, identity, rz, sig, meta) = res?;
                if let Some(sig) = sig {
                    trusted_parts.insert(part.clone(), sig);
                }
                if meta.handled_layout {
                    handled_layout_sheets.insert(identity);
                }
                if meta.handled_filter {
                    handled_filter_sheets.insert(identity);
                }
                if meta.handled_cf {
                    handled_cf_sheets.insert(identity);
                }
                if meta.handled_dv {
                    handled_dv_sheets.insert(identity);
                }
                fallback_ncx_inputs.push((identity, meta.written_non_canon));
                rebuilt_zips.insert(part, rz);
            }
        }
    } else if let Some((part, sheet)) = fallback_jobs.pop() {
        let base_xml = super::read_zip_text(&mut zip, &part)?;
        let (rz, sig, meta) = build_one_fallback(&part, sheet, &base_xml)?;
        if let Some(sig) = sig {
            trusted_parts.insert(part.clone(), sig);
        }
        if meta.handled_layout {
            handled_layout_sheets.insert(sheet.identity);
        }
        if meta.handled_filter {
            handled_filter_sheets.insert(sheet.identity);
        }
        if meta.handled_cf {
            handled_cf_sheets.insert(sheet.identity);
        }
        if meta.handled_dv {
            handled_dv_sheets.insert(sheet.identity);
        }
        fallback_ncx_inputs.push((sheet.identity, meta.written_non_canon));
        rebuilt_zips.insert(part, rz);
    }

    let (style_appender, _) = style_state.into_inner().unwrap();
    let kept_named = named.is_some();
    let updated_styles_pair = style_appender
        .and_then(StyleAppender::finish_with_additions)
        .or_else(|| named.map(|n| (n.xml.into_bytes(), HashMap::new())));
    let mut saved_styles: Option<super::delta::SavedStyles> = None;
    let mut final_style_map: Option<std::sync::Arc<super::delta::StyleMap>> = None;
    let updated_styles = if let Some(fs) = compacted_fresh_styles {
        trusted_parts.insert(STYLES_PART.to_owned(), fs.sig);
        saved_styles = Some(fs.saved);
        Some(fs.xml)
    } else if let Some((bytes, added_sids)) = updated_styles_pair {
        let mut crc = flate2::Crc::new();
        crc.update(&bytes);
        let sig = (crc.sum(), bytes.len() as u64);
        trusted_parts.insert(STYLES_PART.to_owned(), sig);
        if let Some(base_map) = base_style_map.as_ref()
            && let Some(next_map) = base_map.with_appended_xfs(&added_sids, &wb.styles)
        {
            saved_styles = Some(super::delta::SavedStyles::from_map(
                sig,
                std::sync::Arc::clone(&next_map),
            ));
            final_style_map = Some(next_map);
        }
        Some(bytes)
    } else {
        if let Some(base_map) = base_style_map.as_ref()
            && base_map.all_old_unchanged(&wb.styles)
        {
            final_style_map = Some(std::sync::Arc::clone(base_map));
        }
        None
    };

    let mut rebuilt_non_canonical_xfs: HashMap<u64, std::sync::Arc<crate::store::CellStyles>> =
        HashMap::new();
    if let Some(final_map) = final_style_map.as_ref() {
        let n_styles = wb.styles.len().max(1);
        let mut final_canon_vec: Vec<Option<u16>> = vec![None; n_styles];
        final_canon_vec[0] = Some(0);
        for sid in 1..n_styles as u16 {
            final_canon_vec[usize::from(sid)] = final_map.canonical_xf(sid, &wb.styles);
        }
        for (sheet, out) in parallel_ncx_inputs {
            let mut ncx = crate::store::CellStyles::default();
            let src = sheet.source_cells.as_ref();
            let old_ncx = src.and_then(|s| s.non_canonical_xfs());
            let old_ncx_empty = old_ncx.is_none_or(|n| n.is_empty());
            let all_direct_canonical = out
                .direct_xf
                .iter()
                .enumerate()
                .all(|(idx, &opt)| opt.is_none() || final_canon_vec.get(idx).copied().flatten() == opt);
            if !(old_ncx_empty && all_direct_canonical) {
                for (key, &sid) in sheet.styles.iter() {
                    let idx = usize::from(sid);
                    let written_xf = if out.use_orig_xf_ctx
                        && !sheet.style_edits.contains(&key)
                        && out.style_unchanged.get(idx).copied().unwrap_or(false)
                        && src.is_some_and(|s| s.base_styles().get(&key).copied() == Some(sid))
                    {
                        old_ncx
                            .and_then(|n| n.get(&key).copied())
                            .or_else(|| {
                                if sid == 0 {
                                    Some(0)
                                } else {
                                    out.canonical_xf.get(idx).copied().flatten()
                                }
                            })
                            .unwrap_or_else(|| out.direct_xf.get(idx).copied().flatten().unwrap_or(0))
                    } else if sid == 0 {
                        0
                    } else {
                        out.direct_xf.get(idx).copied().flatten().unwrap_or(0)
                    };
                    if final_canon_vec.get(idx).copied().flatten() != Some(written_xf) {
                        ncx.insert(key, written_xf);
                    }
                }
                if out.use_orig_xf_ctx
                    && let Some(old_ncx) = old_ncx
                    && out.style_unchanged.first().copied().unwrap_or(false)
                {
                    let canon0 = final_canon_vec.first().copied().flatten();
                    for (key, &raw_xf) in old_ncx.iter() {
                        if sheet.styles.get(&key).is_none()
                            && sheet.contains(key.row, key.col)
                            && !sheet.style_edits.contains(&key)
                            && src.is_some_and(|s| s.base_styles().get(&key).copied().unwrap_or(0) == 0)
                            && canon0 != Some(raw_xf)
                        {
                            ncx.insert(key, raw_xf);
                        }
                    }
                }
            }
            rebuilt_non_canonical_xfs.insert(sheet.identity, std::sync::Arc::new(ncx));
        }
        for (identity, written_non_canon) in fallback_ncx_inputs {
            let mut ncx = crate::store::CellStyles::default();
            for (key, sid, written_xf) in written_non_canon {
                if final_canon_vec.get(usize::from(sid)).copied().flatten() != Some(written_xf) {
                    ncx.insert(key, written_xf);
                }
            }
            rebuilt_non_canonical_xfs.insert(identity, std::sync::Arc::new(ncx));
        }
    }
    let cell_xfs_preserved = !kept_named && styles_existed && final_style_map.is_some();

    if !styles_existed && updated_styles.is_some() {
        for name in [super::dynamic::RELS, super::dynamic::TYPES] {
            let xml = match extra_parts.get(name) {
                Some(bytes) => super::patch_xml_text(bytes, name)?.into_owned(),
                None => super::read_zip_text(&mut zip, name)?,
            };
            if let Some(next) = declare_styles(&xml, name)? {
                extra_parts.insert(name.to_owned(), next.into_bytes());
            }
        }
    }

    if let Some(sst) = &fresh_sst
        && sst.modified
    {
        let mut crc = flate2::Crc::new();
        crc.update(&sst.xml);
        trusted_parts.insert(sst_part.to_owned(), (crc.sum(), sst.xml.len() as u64));
    }

    let (file, temp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
    let mut out = ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(2));
    let mut wrote_styles = false;

    for i in 0..zip.len() {
        let part = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
        if deleted_parts.contains(&part) {
            continue;
        }
        if let Some(rz) = rebuilt_zips.remove(&part) {
            match rz {
                RebuiltZip::File(tp) => {
                    let mut part_zip = ZipArchive::new(File::open(&tp)?)?;
                    out.raw_copy_file(part_zip.by_index_raw(0)?)?;
                }
                RebuiltZip::Mem(bytes) => {
                    let mut part_zip = ZipArchive::new(std::io::Cursor::new(bytes))?;
                    out.raw_copy_file(part_zip.by_index_raw(0)?)?;
                }
                RebuiltZip::Precomp(entry) => {
                    entry.write_to(&mut out, &part)?;
                }
            }
            continue;
        }
        if let Some(SheetBucket::StagedGrid(staged)) = buckets.remove(&part) {
            let file = staged.reopen()?;
            let staged_len = file.metadata().map(|m| m.len()).unwrap_or(0);
            if staged_len >= 1024 * 1024 {
                if let Some(Some(sig)) = write_parallel_deflate_entry_hinted(
                    &mut out,
                    &part,
                    2,
                    Some("worksheet"),
                    Some(staged_len),
                    None,
                    |w| {
                        let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
                        loop {
                            let chunk = std::io::BufRead::fill_buf(&mut reader)?;
                            if chunk.is_empty() {
                                break;
                            }
                            w.write_all(chunk)?;
                            let n = chunk.len();
                            std::io::BufRead::consume(&mut reader, n);
                        }
                        Ok(true)
                    },
                )? {
                    trusted_parts.insert(part, sig);
                }
            } else {
                out.start_file(&part, opts)?;
                let mut vw = VerifiedXmlWriter::new(&mut out);
                let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
                std::io::copy(&mut reader, &mut vw)?;
                if let Some(sig) = vw.finish(Some("worksheet"))? {
                    trusted_parts.insert(part, sig);
                }
            }
            continue;
        }
        if part == STYLES_PART && let Some(bytes) = &updated_styles {
            out.start_file(STYLES_PART, opts)?;
            out.write_all(bytes)?;
            wrote_styles = true;
            continue;
        }
        if part == sst_part && fresh_sst.as_ref().is_some_and(|s| s.modified) {
            let sst = fresh_sst.as_ref().unwrap();
            if sst.xml.len() >= 2 * 1024 * 1024 {
                let _ = write_parallel_deflate_slice(&mut out, sst_part, 2, Some("sst"), &sst.xml)?;
            } else {
                out.start_file(sst_part, opts)?;
                out.write_all(&sst.xml)?;
            }
            continue;
        }
        if let Some(bytes) = extra_parts.remove(&part) {
            out.start_file(&part, crate::patch::zip_options_for_part(&part, Some(2)))?;
            out.write_all(&bytes)?;
            continue;
        }
        let raw = zip.by_index_raw(i)?;
        if !wb.load_incomplete && (raw.size() == 0 || raw.compressed_size() > 0) {
            trusted_parts.insert(part, (raw.crc32(), raw.size()));
        }
        out.raw_copy_file(raw)?;
    }

    ensure!(rebuilt_zips.is_empty(), "重建工作表部件缺失");
    if let Some(bytes) = &updated_styles
        && !wrote_styles
    {
        out.start_file(STYLES_PART, opts)?;
        out.write_all(bytes)?;
    }
    if let Some(sst) = &fresh_sst
        && !sst.existed_in_zip
    {
        out.start_file(sst_part, opts)?;
        out.write_all(&sst.xml)?;
    }
    if create_metadata {
        out.start_file(super::dynamic::PART, opts)?;
        out.write_all(super::dynamic::METADATA.as_bytes())?;
    }
    if !audit_new_parts.is_empty() {
        let mut keys: Vec<String> = audit_new_parts.keys().cloned().collect();
        keys.sort_unstable();
        for name in keys {
            if let Some(bytes) = audit_new_parts.remove(&name) {
                out.start_file(&name, crate::patch::zip_options_for_part(&name, Some(2)))?;
                out.write_all(&bytes)?;
            }
        }
    }
    out.finish()?.flush()?;
    drop(zip);
    crate::patch::persist_staged(temp, target)?;

    Ok(FreshResult {
        styles: saved_styles,
        trusted_parts,
        handled_layout_sheets,
        handled_filter_sheets,
        handled_freeze_sheets,
        handled_cf_sheets,
        handled_dv_sheets,
        handled_audit,
        rebuilt_non_canonical_xfs,
        updated_clean_shells,
        cell_xfs_preserved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Cell;

    #[test]
    fn dimension_updates_only_the_native_reference_in_the_header() {
        for (attributes, expected) in [
            ("z:ref='Y8' ref='A1:A128'", "z:ref='Y8' ref='A1:Z33000'"),
            ("ref='A1:A128' z:ref='Y8'", "ref='A1:Z33000' z:ref='Y8'"),
            ("z:ref='Y8'", "z:ref='Y8'"),
        ] {
            let prefix = "<worksheet xmlns='http://schemas.openxmlformats.org/spreadsheetml/2006/main' xmlns:z='urn:vendor'>";
            let header = format!("{prefix}<dimension {attributes}/>");
            let changed = update_dimension_in_header(&header, "worksheet", Some((0, 0, 32999, 25)));
            assert_eq!(changed, format!("{prefix}<dimension {expected}/>"));
        }
    }

    #[test]
    fn streamed_drawings_and_both_array_types_roundtrip_with_their_cached_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drawing-arrays.xlsx");
        let marked = crate::textbox::insert_drawing_tag(
            "<s:worksheet xmlns:s=\"urn:w\"><s:sheetData><s:extLst/></s:sheetData><s:tableParts/></s:worksheet>",
            "rId7",
        ).unwrap();
        let tree = roxmltree::Document::parse(&marked).unwrap();
        let tags: Vec<_> = tree
            .root_element()
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name())
            .collect();
        assert_eq!(tags, ["sheetData", "drawing", "tableParts"]);
        let mut wb = Workbook::new_blank();
        let sheet = &mut wb.sheets[0];
        let number = |n| Cell {
            value: Value::Number(n),
            formula: None,
        };
        let formula = |text: &str| Cell {
            formula: Some(text.into()),
            ..Default::default()
        };
        for r in 0..16_384 {
            sheet.set(r, 0, number(f64::from(r)));
        }
        for r in 0..5 {
            sheet.set(r, 9, number(f64::from(2 * r)));
        }
        for r in 0..5 {
            sheet.set(r, 10, number(f64::from(3 * r)));
        }
        sheet.set(0, 1, formula("=SEQUENCE(2,2)"));
        sheet.set(0, 4, formula("=SEQUENCE(1,2)"));
        sheet.arrays.push((CellRef::new(0, 4), (0, 4, 0, 5)));
        sheet.set(0, 7, formula("=SEQUENCE(2)"));
        sheet.set(1, 7, number(109.0));
        let chart = crate::chart_write::chart_from_selection(
            sheet,
            &sheet.name,
            (0, 9, 4, 10),
            "Sales",
            crate::charts::ChartKind::Column,
        );
        sheet.charts.push(chart);
        let png = std::sync::Arc::new(vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 252, 255, 31,
            0, 3, 3, 2, 0, 238, 86, 219, 145, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ]);
        sheet.pictures.push(crate::pic::Picture {
            rect: (1, 3, 9, 5),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "Logo".into(),
            ..Default::default()
        });
        crate::formula::recalc_all(&mut wb);
        assert!(supported(&wb.sheets[0]));
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        receipt.adopt_document(&mut wb, &path, true);
        assert!(!wb.sheets[0].charts[0].part.is_empty());
        let zip =
            |part| String::from_utf8(crate::fixups::read_part_file(&path, part).unwrap()).unwrap();
        let xml = zip("xl/worksheets/sheet1.xml");
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let cell = |s| {
            doc.descendants()
                .find(|n| n.has_tag_name("c") && n.attribute("r") == Some(s))
                .unwrap()
        };
        for (r, cm, range) in [
            ("B1", Some("1"), "B1:C2"),
            ("E1", None, "E1:F1"),
            ("H1", Some("1"), "H1"),
        ] {
            assert_eq!(cell(r).attribute("cm"), cm);
            let f = cell(r).children().find(|n| n.has_tag_name("f")).unwrap();
            assert_eq!(f.attribute("t"), Some("array"));
            assert_eq!(f.attribute("ref"), Some(range));
        }
        let meta = zip(super::super::dynamic::PART);
        // Other producers may keep unrelated cell metadata before the dynamic record.
        let meta = meta.replace("<cellMetadata count=\"1\">","<cellMetadata count=\"2\"><bk/>");
        let xml = xml.replace("cm=\"1\"","cm=\"2\"");
        crate::fixups::write_parts(&path,&[(super::super::dynamic::PART.into(),meta.into_bytes()),
            ("xl/worksheets/sheet1.xml".into(),xml.into_bytes())]).unwrap();
        let mut reopened = crate::xlsx::load(&path).unwrap();
        let s = &reopened.sheets[0];
        assert_eq!(s.arrays, [(CellRef::new(0, 4), (0, 4, 0, 5))]);
        assert_eq!(s.spill_shapes[&CellRef::new(0, 1)], (2, 2));
        assert_eq!(s.spill_shapes[&CellRef::new(0, 7)], (0, 0));
        assert!(s.spilled.contains(&CellRef::new(1, 2)));
        assert_eq!(s.value(1, 2), Value::Number(4.0));
        assert_eq!(s.value(0, 5), Value::Number(2.0));
        assert_eq!(s.value(1, 7), Value::Number(109.0));
        assert_eq!(s.charts.len(), 1);
        assert_eq!(s.charts[0].series[0].vals, [3.0, 6.0, 9.0, 12.0]);
        assert_eq!(s.pictures.len(), 1);
        assert_eq!(
            crate::fixups::read_part_file(&path, &s.pictures[0].part).as_ref(),
            Some(&*png)
        );
        reopened.sheets[0].remove(1, 7);
        crate::formula::recalc_all(&mut reopened);
        assert_eq!(reopened.sheets[0].value(1, 7), Value::Number(2.0));
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &reopened).unwrap();
        assert!(receipt.used_cell_delta);
        let again = crate::xlsx::load(&path).unwrap();
        assert_eq!(again.sheets[0].spill_shapes[&CellRef::new(0, 7)], (2, 1));
        assert_eq!(again.sheets[0].charts.len(), 1);
        // A drawing that contains only a textbox initially has no chart/image relationships.
        let other = dir.path().join("textbox-chart.xlsx");
        let mut secondary = Workbook::new_blank();
        let s = &mut secondary.sheets[0];
        s.set(1, 0, number(1.0));
        s.set(1, 1, number(7.0));
        s.textboxes.push(crate::textbox::TextBox {
            text: "Label".into(),
            ..Default::default()
        });
        s.charts.push(crate::chart_write::chart_from_selection(
            s,
            &s.name,
            (0, 0, 1, 1),
            "Second",
            crate::charts::ChartKind::Line,
        ));
        crate::xlsx::save_atomic(&other, &secondary).unwrap();
        let back = crate::xlsx::load(&other).unwrap();
        assert_eq!(back.sheets[0].textboxes[0].text, "Label");
        assert_eq!(back.sheets[0].charts[0].series[0].vals, [7.0]);
    }

    #[test]
    fn streamed_table_notes_sparkline_and_rich_runs_survive_fresh_and_existing_atomic_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("objects.xlsx");
        let mut wb = Workbook::new_blank();
        let sheet = wb.sheet_mut(0);
        for r in 0..16_384 {
            sheet.set(r,0,Cell { value: Value::Number(f64::from(r)), formula: None });
        }
        sheet.set(0,0,Cell { value: Value::Text("Sales".into()), formula: None });
        let text = Cell { value: Value::Text("part 2".into()), formula: None };
        sheet.set(0,1,text.clone());
        let mut first = crate::richtext::RichRun::plain("part ");
        first.bold = true;
        first.font = Some("A&B \"C\"".into());
        let runs = vec![first,crate::richtext::RichRun::plain("2")];
        sheet.rich.insert((0,1),runs.clone());
        sheet.tables.push(crate::table::Table { name:"SalesTable".into(),display:"SalesTable".into(),
            range:(0,0,9,0),columns:vec!["Sales".into()],column_ids:vec![1],header_row:true, ..Default::default() });
        let note = crate::notes::Note {r:0,c:1,author:"Reviewer".into(),text:"retain comment".into()};
        sheet.notes.insert(CellRef::new(0,1),note.clone());
        let spark = crate::sparkline::Sparkline { r:4,c:2,source_sheet:Some("Sheet1".into()),rect:(1,0,3,0), ..Default::default() };
        sheet.sparklines.push(spark.clone());
        let textbox = crate::textbox::TextBox {text:"Quarterly report".into(), ..Default::default()};
        sheet.textboxes.push(textbox.clone());
        assert!(supported(sheet));
        crate::xlsx::save_atomic(&path,&wb).unwrap();
        let mut saved = crate::xlsx::load(&path).unwrap();
        assert_eq!(saved.sheets[0].rich[&(0,1)],runs);
        assert_eq!(saved.sheets[0].notes[&CellRef::new(0,1)],note);
        assert_eq!(saved.sheets[0].sparklines,[spark.clone()]);
        assert_eq!(saved.sheets[0].textboxes[0].text,textbox.text);
        assert_eq!(saved.sheets[0].tables[0].range,(0,0,9,0));
        // A formatting-only rich edit leaves the cell's searchable text identical.
        // Capture a vendor element in another row and require lexical preservation.
        let part = saved.sheets[0].source_part.clone().unwrap();
        let xml = String::from_utf8(crate::fixups::read_part_file(&path,&part).unwrap()).unwrap();
        let raw = "<?keep row?><c r=\"A16384\" t=\"n\"><v>016383.00</v></c>";
        let tagged = xml.replace("<c r=\"A16384\"><v>16383</v></c>",raw);
        assert_ne!(xml,tagged);
        crate::fixups::write_parts(&path,&[(part.clone(),tagged.into_bytes())]).unwrap();
        saved = crate::xlsx::load(&path).unwrap();
        saved.sheets[0].rich.get_mut(&(0,1)).unwrap()[1].italic = true;
        saved.sheets[0].rich_dirty = true;
        let receipt = crate::xlsx::save_atomic_with_receipt(&path,&saved).unwrap();
        assert!(receipt.used_cell_delta);
        receipt.adopt_document(&mut saved,&path,true);
        let reopened = crate::xlsx::load(&path).unwrap();
        assert!(reopened.sheets[0].rich[&(0,1)][1].italic);
        assert_eq!(reopened.sheets[0].tables[0].columns,["Sales"]);
        assert_eq!(reopened.sheets[0].notes[&CellRef::new(0,1)],note);
        assert_eq!(reopened.sheets[0].sparklines,[spark]);
        assert_eq!(reopened.sheets[0].textboxes[0].text,textbox.text);
        saved.sheets[0].rich.remove(&(0,1));
        saved.sheets[0].rich_dirty = true;
        crate::xlsx::save_atomic(&path,&saved).unwrap();
        let reopened = crate::xlsx::load(&path).unwrap();
        assert!(!reopened.sheets[0].rich.contains_key(&(0,1)));
        assert_eq!(reopened.sheets[0].get(0,1).as_deref(),Some(&text));
        let xml = String::from_utf8(crate::fixups::read_part_file(&path,&part).unwrap()).unwrap();
        assert!(xml.contains(raw));
    }

    #[test]
    fn streamed_dense_styles_inherited_defaults_filter_and_hyperlink_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("styles.xlsx");
        let mut wb = Workbook::new_blank();
        let bold = wb.styles.intern(crate::style::CellStyle { bold: true, ..Default::default() });
        let italic = wb.styles.intern(crate::style::CellStyle { italic: true, ..Default::default() });
        let quoted = wb.styles.intern(crate::style::CellStyle { strikethrough: true, ..Default::default() });
        wb.styles.set_quote(quoted, true);
        let sheet = wb.sheet_mut(0);
        for r in 5..16_389 {
            sheet.set(r, 3, Cell { value: Value::Number(r as f64), formula: None });
            sheet.set_style(r, 3, bold);
        }
        sheet.set_col_style(5, italic);
        sheet.set_row_style(7, italic);
        sheet.set(7, 4, Cell {value: Value::Number(123.), formula: None});
        sheet.set(10, 5, Cell { value: Value::Bool(true), formula: None });
        sheet.set(11, 5, Cell { value: Value::Bool(false), formula: None });
        sheet.set_style(11, 5, 0);
        sheet.set_style(12, 5, 0);
        sheet.set(14, 4, Cell { value: Value::Text("0123".into()), formula: None });
        sheet.set_style(14, 4, quoted);
        sheet.set_style(15, 4, quoted);
        sheet.filter = Some(crate::sort_filter::Filter::new(5, 3, 100, 3));
        sheet.hyperlinks.insert((9,3), crate::hyperlinks::Hyperlink { location: "Sheet1!D6".into(), ..Default::default() });
        assert!(supported(sheet));
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let back = crate::xlsx::load(&path).unwrap();
        let sh = back.sheet(0);
        assert!(back.styles.get(sh.style_of(16_388, 3)).bold);
        assert!(back.styles.get(sh.style_of(10, 5)).italic);
        assert!(back.styles.get(sh.style_of(7, 10)).italic);
        assert!(!back.styles.get(sh.style_of(11, 5)).italic);
        assert!(!back.styles.get(sh.style_of(12, 5)).italic);
        assert_eq!(sh.filter.as_ref().unwrap().range, (5, 3, 100, 3));
        assert_eq!(sh.hyperlinks[&(9,3)].location, "Sheet1!D6");
        let xml = String::from_utf8(crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
        assert!(xml.contains(r#"ref="D6:F16389""#), "incorrect used range");
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let xf = |address| doc.descendants().find(|n| n.attribute("r") == Some(address)).unwrap().attribute("s").unwrap();
        assert_eq!(xf("E15"), xf("E16"));
        let row_xf = doc.descendants().find(|n| n.tag_name().name()=="row" && n.attribute("r")==Some("8")).unwrap().attribute("s");
        let col_xf = doc.descendants().find(|n| n.tag_name().name()=="col" && n.attribute("min")==Some("6")).unwrap().attribute("style");
        assert_eq!(Some(xf("E8")),row_xf);
        assert_eq!(Some(xf("F11")),col_xf);
        assert_ne!(xf("F11"),"0");
        assert!(back.styles.quote_of(sh.style_of(15, 4)));
    }

    #[test]
    fn streaming_keeps_sparse_xfs_formatted_blanks_and_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.xlsx");
        let mut wb = Workbook::new_blank();
        let bold = wb.styles.intern(crate::style::CellStyle { bold: true, ..Default::default() });
        let sh = &mut wb.sheets[0];
        for r in 0..16_384 {
            sh.set(r, 1, Cell { value: Value::Number(r as f64), formula: None });
        }
        sh.set(4, 25, Cell { value: Value::Number(26.0), formula: None });
        sh.set_style(4, 1, bold);
        sh.set_style(4, 0, bold);
        sh.set_style(17_000, 7, bold);
        sh.rows.set(4, 48.0);
        sh.cols.set(7, 160.0);
        sh.merges.push((3, 5, 3, 6));
        assert!(supported(sh));
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let back = crate::xlsx::load(&path).unwrap();
        let sh = &back.sheets[0];
        let xml = crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap();
        let doc = roxmltree::Document::parse(std::str::from_utf8(&xml).unwrap()).unwrap();
        let row = doc.descendants().find(|n| n.has_tag_name("row") && n.attribute("r") == Some("5")).unwrap();
        assert!(row.attribute("spans").is_none());
        assert_eq!(sh.value(4, 25), Value::Number(26.0));
        assert_eq!(sh.value(4, 1), Value::Number(4.0));
        assert_eq!(sh.value(16_383, 1), Value::Number(16_383.0));
        assert!(matches!(sh.value(4, 0), Value::Empty));
        for (r, c) in [(4, 1), (4, 0), (17_000, 7)] {
            assert!(back.styles.get(sh.style_of(r, c)).bold);
        }
        assert_eq!(sh.rows.size(4), 48.0);
        assert!((sh.cols.size(7) - 160.0).abs() < 1.0);
        assert!(sh.merges.contains(&(3, 5, 3, 6)));
    }

    #[test]
    fn streamed_cells_and_dom_sibling_survive_atomic_save_and_followup_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.xlsx");
        let mut wb = Workbook::new_blank();
        for r in 0..16_384 {
            wb.sheets[0].set(
                r,
                2,
                Cell {
                    value: Value::Number(f64::from(r)),
                    formula: None,
                },
            );
        }
        let text = Cell {
            value: Value::Text(" 空格 <&>\t\n".into()),
            formula: None,
        };
        let formula = Cell {
            value: Value::Number(3.0),
            formula: Some("=C4".into()),
        };
        wb.sheets[0].set(1, 3, text.clone());
        wb.sheets[0].set(4, 4, formula.clone());
        for (r, value, expr) in [
            (5, Value::Bool(true), None),
            (6, Value::Text(" cached <&> ".into()), Some("=D2")),
            (7, Value::Error(crate::formula::ErrKind::Div0), Some("=1/0")),
            (8, Value::Empty, Some("=A1")),
        ] {
            wb.sheets[0].set(r, 0, Cell { value, formula: expr.map(Into::into) });
        }
        let mut scenario = crate::scenarios::Scenario::new("Forecast");
        scenario.cells.push(((0, 2), "42".into()));
        wb.sheets[0].scenarios.push(scenario.clone());
        assert!(supported(&wb.sheets[0]));
        let mut other = Sheet::new("Mixed");
        other.set(5, 5, text.clone());
        wb.sheets.push(other);
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let part = &crate::patch::sheet_targets(&path).unwrap()["Sheet1"];
        let xml = String::from_utf8(crate::fixups::read_part_file(&path, part).unwrap()).unwrap();
        assert!(xml.contains("ref=\"A1:E16384\""));
        assert!(xml.contains("t=\"inlineStr\""));
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let children: Vec<_> = doc.root_element().children().filter(|n| n.is_element())
            .map(|n| n.tag_name().name()).collect();
        let position = |name| children.iter().position(|&child| child == name).unwrap();
        assert!(position("sheetData") < position("scenarios"));
        assert!(position("scenarios") < position("pageMargins"));
        let mut back = crate::xlsx::load(&path).unwrap();
        assert_eq!(back.sheets[0].scenarios, [scenario]);
        assert_eq!(back.sheets[0].get(16_383, 2), wb.sheets[0].get(16_383, 2));
        assert_eq!(back.sheets[0].get(1, 3).as_deref(), Some(&text));
        assert_eq!(back.sheets[0].get(4, 4).as_deref(), Some(&formula));
        for r in 5..=8 {
            assert_eq!(back.sheets[0].get(r, 0), wb.sheets[0].get(r, 0));
        }
        assert_eq!(back.sheets[1].get(5, 5).as_deref(), Some(&text));
        back.sheets[0].set(16_383, 2, formula.clone());
        crate::xlsx::save_atomic(&path, &back).unwrap();
        assert_eq!(
            crate::xlsx::load(&path).unwrap().sheets[0].get(16_383, 2).as_deref(),
            Some(&formula)
        );
    }

    #[test]
    fn parallel_multisheet_fresh_save_deduplicates_repeated_strings_into_sst() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multisheet-sst.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "DeptA".into();
        let mut s2 = Sheet::new("DeptB");
        for r in 0..16_384 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Text(if r % 2 == 0 { "研发部 ".into() } else { "财务部<&>".into() }),
                    formula: None,
                },
            );
            s2.set(
                r,
                0,
                Cell {
                    value: Value::Text(if r % 3 == 0 { "研发部 ".into() } else { "运营部".into() }),
                    formula: None,
                },
            );
        }
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text("唯一字符串".into()),
                formula: None,
            },
        );
        let mut dom_sibling = Sheet::new("SmallDom");
        dom_sibling.set(
            0,
            0,
            Cell {
                value: Value::Text("DOM专属字符串".into()),
                formula: None,
            },
        );
        wb.sheets.push(s2);
        wb.sheets.push(dom_sibling);
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let targets = crate::patch::sheet_targets(&path).unwrap();
        let xml_a = String::from_utf8(crate::fixups::read_part_file(&path, &targets["DeptA"]).unwrap()).unwrap();
        assert!(xml_a.contains("t=\"s\""), "repeated strings must use SST");
        assert!(xml_a.contains("t=\"inlineStr\""), "1-off unique string stays inline");

        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Text("研发部 ".into()));
        assert_eq!(reopened.sheets[0].value(1, 0), Value::Text("财务部<&>".into()));
        assert_eq!(reopened.sheets[0].value(0, 1), Value::Text("唯一字符串".into()));
        assert_eq!(reopened.sheets[1].value(1, 0), Value::Text("运营部".into()));
        assert_eq!(reopened.sheets[2].value(0, 0), Value::Text("DOM专属字符串".into()));
    }

    #[test]
    fn physical_worksheet_corruption_rejects_buffered_and_streamed_open() {
        use std::io::Cursor;
        const PART: &str = "xl/worksheets/sheet1.xml";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("damaged.xlsx");
        crate::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let source = std::fs::read(&path).unwrap();
        for rows in [25, 28_000] {
            let mut xml = String::from(r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#);
            for n in 1..=rows {
                use std::fmt::Write;
                write!(xml, r#"<row r="{n}"><c r="A{n}"><v>{n}</v></c></row>"#).unwrap();
            }
            xml.push_str("</sheetData></worksheet>");
            let bytes = xml.as_bytes();
            let mut original_crc = flate2::Crc::new();
            original_crc.update(bytes);
            for bad_crc in [false, true] {
                let truncated = if bad_crc { bytes } else { &bytes[..bytes.len() * 3 / 4] };
                let (mut deflated, _) = deflate_raw_chunk(truncated, 2, bad_crc).unwrap();
                if !bad_crc { deflated.push(0b111); } // reserved block type after a long valid prefix
                let crc = original_crc.sum() ^ u32::from(bad_crc);
                let part = build_single_entry_zip(PART, crc, bytes.len() as u64, &[deflated]).unwrap();
                let mut damaged_part = ZipArchive::new(Cursor::new(part)).unwrap();
                let mut base = ZipArchive::new(Cursor::new(&source)).unwrap();
                let mut output = ZipWriter::new(Cursor::new(Vec::new()));
                for i in 0..base.len() {
                    let item = base.by_index(i).unwrap();
                    if item.name().unwrap().as_ref() == PART {
                        output.raw_copy_file(damaged_part.by_index(0).unwrap()).unwrap();
                    } else {
                        output.raw_copy_file(item).unwrap();
                    }
                }
                let image = output.finish().unwrap().into_inner();
                std::fs::write(&path, &image).unwrap();
                let error = crate::xlsx::load(&path).err().expect("a corrupt worksheet cannot be opened as a complete workbook");
                assert!(format!("{error:#}").contains(PART), "{error:#}");
                assert_eq!(std::fs::read(&path).unwrap(), image);
            }
        }
    }

    #[test]
    fn large_sheet_row_bands_and_staged_entries_survive_independent_zip_reads() {
        use std::io::{Cursor, Read};
        let mut workbook = Workbook::new_blank();
        let sheet = &mut workbook.sheets[0];
        for row in 0..40_123 {
            sheet.set(row, 0, Cell { value: Value::Number(f64::from(row)), formula: None });
            sheet.set(row, 1, Cell {
                value: Value::Number(f64::from(row + 1)),
                formula: Some(format!("=A{}+1",row + 1).into()),
            });
        }
        let shell = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;
        let (entry, signature) = write_sheet_parallel_zip("sheet.xml", shell, sheet, None, &[], &crate::FormulaNames::default())
            .unwrap().expect("parallel bands");
        let zip = entry.to_single_entry_zip("sheet.xml").unwrap();
        let mut xml = Vec::new();
        let mut archive = ZipArchive::new(Cursor::new(zip)).unwrap();
        archive.by_index(0).unwrap().read_to_end(&mut xml).unwrap();
        let mut crc = flate2::Crc::new();
        crc.update(&xml);
        assert_eq!(signature, Some((crc.sum(), xml.len() as u64)));
        let text = std::str::from_utf8(&xml).unwrap();
        assert_eq!(text.matches("<row ").count(), 40_123);
        assert!(text.contains("r=\"B40123\"") && text.ends_with("</sheetData></worksheet>"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("banded.xlsx");
        crate::xlsx::save_atomic(&path, &workbook).unwrap();
        let loaded = crate::xlsx::load(&path).unwrap();
        for row in 0..40_123 {
            assert_eq!(loaded.sheets[0].value(row, 1), Value::Number(f64::from(row + 1)));
        }

        let mut out = ZipWriter::new(Cursor::new(Vec::new()));
        let signature = write_parallel_deflate_entry(&mut out, "sheet.xml", 2, Some("worksheet"), |w| {
            w.write_all(b"<worksheet>")?;
            for _ in 0..3 { w.write_all(&xml)?; }
            w.write_all(b"</worksheet>")?;
            Ok(true)
        }).unwrap().flatten().unwrap();
        let mut archive = ZipArchive::new(out.finish().unwrap()).unwrap();
        let mut actual = Vec::new();
        archive.by_index(0).unwrap().read_to_end(&mut actual).unwrap();
        assert_eq!(actual.len() as u64, signature.1);
        assert_eq!(actual.strip_prefix(b"<worksheet>").unwrap().strip_suffix(b"</worksheet>").unwrap(), xml.repeat(3));

        let mut output = ZipWriter::new(Cursor::new(Vec::new()));
        let invalid = write_parallel_deflate_entry(&mut output, "broken.xml", 2, Some("worksheet"), |w| {
            for _ in 0..3 { w.write_all(&xml)?; }
            Ok(true)
        }).unwrap();
        assert_eq!(invalid, Some(None), "multiple roots must never receive a trusted signature");
        assert!(write_parallel_deflate_entry(&mut output, "declined.xml", 2, Some("worksheet"), |w| {
            for _ in 0..3 { w.write_all(&xml)?; }
            Ok(false)
        }).unwrap().is_none());
        assert_eq!(ZipArchive::new(output.finish().unwrap()).unwrap().len(), 1);
    }

    #[test]
    fn parallel_rfc1951_deflate_crc_combine_and_xml_checker() {
        use std::io::Read;
        // 1. Verify crc32_combine across varied chunk sizes
        let payload: Vec<u8> = (0..120_000u32)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8)
            .collect();
        let mut full_crc = flate2::Crc::new();
        full_crc.update(&payload);
        let expected_crc = full_crc.sum();

        for split in [0usize, 1, 7, 63, 4096, 65537, payload.len()] {
            let mut c1 = flate2::Crc::new();
            c1.update(&payload[..split]);
            let mut c2 = flate2::Crc::new();
            c2.update(&payload[split..]);
            let combined = crc32_combine(c1.sum(), c2.sum(), (payload.len() - split) as u64);
            assert_eq!(combined, expected_crc, "split={split}");
        }

        // 2. Verify multi-chunk raw RFC 1951 deflate + build_single_entry_zip roundtrip
        let chunks: Vec<&[u8]> = payload.chunks(29_999).collect();
        let mut comp_chunks = Vec::new();
        let mut total_crc = 0u32;
        let mut total_len = 0u64;
        for (i, ch) in chunks.iter().enumerate() {
            let (comp, crc) = deflate_raw_chunk(ch, 2, i + 1 == chunks.len()).unwrap();
            total_crc = if total_len == 0 {
                crc
            } else {
                crc32_combine(total_crc, crc, ch.len() as u64)
            };
            total_len += ch.len() as u64;
            comp_chunks.push(comp);
        }
        assert_eq!(total_crc, expected_crc);
        assert_eq!(total_len, payload.len() as u64);
        let mini = build_single_entry_zip("xl/worksheets/sheet1.xml", total_crc, total_len, &comp_chunks).unwrap();
        let mut za = ZipArchive::new(std::io::Cursor::new(mini)).unwrap();
        let mut out = Vec::new();
        za.by_index(0).unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out, payload);

        // 3. Verify XmlCheckState accepts valid documents & rejects malformed ones
        let ok_xml = "\u{feff}<?xml version=\"1.0\"?><!-- c --><x:worksheet xmlns:x=\"u\"><x:sheetData><x:row r=\"1\"><x:c r=\"A1\"><x:v>42</x:v></x:c></x:row></x:sheetData></x:worksheet>";
        let mut st = XmlCheckState::new_document();
        for piece in ok_xml.as_bytes().chunks(7) {
            st.feed(piece);
        }
        assert!(st.finish_document(Some("worksheet")));
        assert!(!st.finish_document(Some("workbook")));

        for bad in [
            "<worksheet><row></worksheet>",
            "<worksheet/><extra/>",
            "text<worksheet/>",
            "<worksheet><c r=\"A1></worksheet>",
            "<worksheet><row><!-- unclosed</worksheet>",
        ] {
            let mut st = XmlCheckState::new_document();
            st.feed(bad.as_bytes());
            assert!(!st.finish_document(Some("worksheet")), "must reject: {bad}");
        }
    }

    #[test]
    fn direct_layout_metadata_and_parallel_sheet_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("direct-meta-parallel.xlsx");
        let mut wb = Workbook::new_blank();
        wb.calc_manual = true;
        wb.names.push(("Rate".into(), None, "=0.08".into()));
        let bold_sid = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            fill: Some([230, 240, 255]),
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.tab_color = Some([255, 128, 0]);
            sh.freeze = Some((2, 1));
            sh.cols.set(0, 140.0);
            sh.hidden_cols.insert(3);
            sh.rows.set(0, 36.0);
            sh.rows.set(500, 42.0);
            sh.hidden_rows.insert_range(10, 15);
            sh.hidden_rows_user.insert_range(10, 15);
            sh.row_levels.insert(5, 1);
            sh.col_levels.insert(2, 1);
            sh.merges.push((0, 0, 0, 1));
            sh.filter = Some(crate::sort_filter::Filter::new(1, 0, 100, 2));
            sh.page.landscape = true;
            sh.page.print_area = Some((0, 0, 50, 2));
            for r in 0..35_000u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Number(f64::from(r) * 1.25),
                        formula: None,
                    },
                );
                if r % 500 == 0 {
                    sh.set_style(r, 0, bold_sid);
                }
            }
        }
        let mut hidden_sh = crate::model::Sheet::new("HiddenTab");
        hidden_sh.hidden = true;
        hidden_sh.set(
            0,
            0,
            Cell {
                value: Value::Text("后台数据".into()),
                formula: None,
            },
        );
        wb.sheets.push(hidden_sh);

        assert!(
            can_write_direct(&wb, false),
            "workbook with layout/meta must qualify for write_direct"
        );
        crate::xlsx::save(&path, &wb).unwrap();

        let (back, diag) = crate::xlsx::load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(back.calc_manual);
        assert_eq!(back.names.len(), 1);
        let s0 = &back.sheets[0];
        assert_eq!(s0.tab_color, Some([255, 128, 0]));
        assert_eq!(s0.freeze, Some((2, 1)));
        assert!((s0.rows.size(0) - 36.0).abs() < 0.5);
        assert!((s0.rows.size(500) - 42.0).abs() < 0.5);
        assert!(s0.hidden_cols.contains(&3));
        assert!(s0.hidden_rows.is_empty() && s0.hidden_rows_user.contains(&12));
        assert_eq!(s0.merges, vec![(0, 0, 0, 1)]);
        assert!(s0.page.landscape);
        assert_eq!(s0.page.print_area, Some((0, 0, 50, 2)));
        assert!(back.styles.get(s0.style_of(500, 0)).bold);
        assert_eq!(s0.value(34_999, 0), Value::Number(34_999.0 * 1.25));
        assert!(back.sheets[1].hidden);
        assert_eq!(back.sheets[1].value(0, 0), Value::Text("后台数据".into()));
    }

    #[test]
    fn direct_save_then_delta_edit_and_encrypted_memory_hyperlink_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("direct-to-delta.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].freeze = Some((1, 0));
        wb.sheets[0].rows.set(0, 32.0);
        wb.sheets[0].cols.set(0, 128.0);
        for r in 0..2_000u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(f64::from(r)),
                    formula: None,
                },
            );
        }
        crate::xlsx::save(&path, &wb).unwrap();

        let (mut loaded, _) = crate::xlsx::load_diag(&path).unwrap();
        loaded.sheets[0].set(
            5,
            0,
            Cell {
                value: Value::Number(999.5),
                formula: None,
            },
        );
        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
        assert!(receipt.used_cell_delta, "1-cell edit after direct save must use delta");

        let (after_delta, diag) = crate::xlsx::load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert_eq!(after_delta.sheets[0].freeze, Some((1, 0)));
        assert!((after_delta.sheets[0].rows.size(0) - 32.0).abs() < 0.5);
        assert_eq!(after_delta.sheets[0].value(5, 0), Value::Number(999.5));
        assert_eq!(after_delta.sheets[0].value(1_999, 0), Value::Number(1_999.0));

        // Encrypted workbook with internal hyperlink roundtrip via in-memory Cursor loader
        let enc_path = dir.path().join("encrypted-internal-link.xlsx");
        let mut ewb = Workbook::new_blank();
        ewb.encryption = Some(crate::crypto::EncryptionSettings::new("pw123"));
        ewb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("跳转".into()),
                formula: None,
            },
        );
        ewb.sheets[0].hyperlinks.insert(
            (0, 0),
            crate::hyperlinks::Hyperlink {
                location: "Sheet1!A10".into(),
                tooltip: "去第10行".into(),
                ..Default::default()
            },
        );
        ewb.sheets[0].hyperlinks_dirty = true;
        crate::xlsx::save(&enc_path, &ewb).unwrap();

        let (dec_wb, dec_diag) = crate::xlsx::load_with_password_diag(&enc_path, "pw123").unwrap();
        assert!(dec_diag.is_complete());
        let link = dec_wb.sheets[0].hyperlinks.get(&(0, 0)).expect("internal hyperlink preserved");
        assert_eq!(link.location, "Sheet1!A10");
    }

    #[test]
    fn cse_array_cached_values_survive_rebuild_without_dynamic_arrays() {
        use crate::structural::{Structural, apply_structural_wb};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cse_only.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(20.0), formula: None });
        wb.sheets[0].set(2, 0, Cell { value: Value::Number(30.0), formula: None });
        wb.sheets[0].set(0, 2, Cell { value: Value::Number(100.0), formula: Some("=A1:A3*10".into()) });
        wb.sheets[0].set(1, 2, Cell { value: Value::Number(200.0), formula: None });
        wb.sheets[0].set(2, 2, Cell { value: Value::Number(300.0), formula: None });
        wb.sheets[0].arrays.push((CellRef::new(0, 2), (0, 2, 2, 2)));
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let (mut loaded, _) = crate::xlsx::load_diag(&path).unwrap();
        apply_structural_wb(&mut loaded, 0, &Structural::InsertRows { at: 0, n: 1 });
        apply_structural_wb(&mut loaded, 0, &Structural::InsertCols { at: 0, n: 1 });
        crate::formula::recalc_all(&mut loaded);
        assert!(!has_dynamic(&loaded.sheets[0]), "CSE-only workbook has no dynamic arrays");
        assert!(loaded.sheets[0].spilled.contains(&CellRef::new(2, 3)));
        crate::xlsx::save_atomic(&path, &loaded).unwrap();

        let (reloaded, diag) = crate::xlsx::load_diag(&path).unwrap();
        assert!(!diag.has_fatal());
        assert_eq!(reloaded.sheets[0].value(1, 3), Value::Number(100.0));
        assert_eq!(reloaded.sheets[0].value(2, 3), Value::Number(200.0));
        assert_eq!(reloaded.sheets[0].value(3, 3), Value::Number(300.0));
    }

    #[test]
    fn xml_check_state_merge_speculative_fails_closed_on_malformed_and_split_boundaries() {
        let run_split = |chunks: &[&[u8]], expected_root: Option<&str>| -> bool {
            let mut acc = XmlCheckState::new_document();
            acc.feed(chunks[0]);
            for chunk in &chunks[1..] {
                let mut frag = XmlCheckState::new_fragment();
                frag.feed(chunk);
                if !acc.merge_speculative(&frag) {
                    return false;
                }
            }
            acc.finish_document(expected_root)
        };

        // 1. Valid multi-chunk document (attributes, CJK UTF-8, comments, CDATA, trailing WS)
        assert!(run_split(
            &[
                r#"<?xml version="1.0" encoding="UTF-8"?><worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>中文"#.as_bytes(),
                br#"</t></is></c></row><!-- ok --><row r="2"><c r="A2"><v>42</v></c></row>"#,
                br#"<row r="3"><c r="A3"><![CDATA[a<b&c]]></c></row></sheetData></worksheet>   "#,
            ],
            Some("worksheet"),
        ));

        // 2. Wrong expected root fails closed
        assert!(!run_split(
            &[b"<worksheet><sheetData>", b"</sheetData></worksheet>"],
            Some("sst"),
        ));

        // 3. Split mid-tag fails closed
        assert!(!run_split(
            &[b"<worksheet><row r=\"1\"", b"></row></worksheet>"],
            Some("worksheet"),
        ));

        // 4. Split mid-UTF-8 multibyte character fails closed
        let cjk = "账".as_bytes();
        let mut p1 = b"<worksheet><t>".to_vec();
        p1.extend_from_slice(&cjk[..1]);
        let mut p2 = cjk[1..].to_vec();
        p2.extend_from_slice(b"</t></worksheet>");
        assert!(!run_split(&[&p1, &p2], Some("worksheet")));

        // 5. Split mid-comment fails closed
        assert!(!run_split(
            &[b"<worksheet><!-- half", b" comment --></worksheet>"],
            Some("worksheet"),
        ));

        // 6. Negative depth (extra closing tag) fails closed
        assert!(!run_split(
            &[b"<worksheet><a/>", b"</a></worksheet>"],
            Some("worksheet"),
        ));

        // 7. Duplicate root element fails closed
        assert!(!run_split(
            &[b"<worksheet><a/>", b"</worksheet><worksheet/>"],
            Some("worksheet"),
        ));

        // 8. Trailing non-whitespace text after root close fails closed
        assert!(!run_split(
            &[b"<worksheet><a/>", b"</worksheet>junk"],
            Some("worksheet"),
        ));

        // 9. Trailing CDATA after root close fails closed
        assert!(!run_split(
            &[b"<worksheet><a/>", b"</worksheet><![CDATA[x]]>"],
            Some("worksheet"),
        ));

        // 10. Unclosed comment after root close fails closed
        assert!(!run_split(
            &[b"<worksheet><a/>", b"</worksheet><!-- unterminated"],
            Some("worksheet"),
        ));

        // 11. Chunk 0 ends before root opens (depth == 0) fails closed
        assert!(!run_split(
            &[b"<?xml version=\"1.0\"?>", b"<worksheet/>"],
            Some("worksheet"),
        ));

        // 12. Extra chunk after root already closed fails closed
        assert!(!run_split(
            &[b"<worksheet><a/>", b"</worksheet>", b"   "],
            Some("worksheet"),
        ));
    }

    #[test]
    fn inline_str_zero_alloc_roundtrip_matches_encode_xstring_xml() {
        let samples = [
            "plain ascii 123",
            "  leading and trailing spaces  ",
            "中文与Emoji🚀表头",
            "A & B < C > D \"E\" 'F'",
            "literal _x0041_ and _x000D_ and _x1a2B_ vs _x123_ and _xGGGG_",
            "line1\nline2\tcol\r\nend",
            "ctrl\x00\x07\x0B\x1F and nonchars \u{FFFE}\u{FFFF}",
            "",
        ];
        for s in samples {
            let mut fast = Vec::new();
            crate::xml_text::push_xstring_text(&mut fast, s);
            let ref_xml = crate::xml_text::xstring_text(s);
            assert_eq!(
                std::str::from_utf8(&fast).unwrap(),
                ref_xml.as_ref(),
                "zero-alloc encoder mismatch for {s:?}"
            );
        }

        // Roundtrip an actual large workbook (>16,384 cells so unique strings use inlineStr!)
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inline-str-roundtrip.xlsx");
        let mut wb = Workbook::new_blank();
        let bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..wb.styles.get(0).clone()
        });
        {
            let sh = wb.sheet_mut(0);
            for r in 0..17_000u32 {
                sh.set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
            }
            for (idx, &s) in samples.iter().enumerate() {
                if s.is_empty() {
                    continue;
                }
                let r = idx as u32;
                sh.set(r, 1, Cell { value: Value::Text(s.into()), formula: None });
                if idx % 2 == 0 {
                    sh.set_style(r, 1, bold);
                }
            }
            // Cached formula text value also exercises zero-alloc `push_xstring_xml_bytes`
            sh.set(
                10,
                1,
                Cell {
                    value: Value::Text("formula & <tag> _x0041_".into()),
                    formula: Some("=\"formula & <tag> _x0041_\"".into()),
                },
            );
        }
        crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        let xml = String::from_utf8(
            crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap(),
        )
        .unwrap();
        assert!(
            xml.contains("t=\"inlineStr\""),
            "unique strings on >16k-cell sheet must be emitted as inlineStr"
        );
        let loaded = crate::xlsx::load(&path).unwrap();
        for (idx, &s) in samples.iter().enumerate() {
            if s.is_empty() {
                continue;
            }
            assert_eq!(
                loaded.sheets[0].value(idx as u32, 1),
                Value::Text(s.into()),
                "inlineStr roundtrip mismatch at row {idx}"
            );
        }
        assert_eq!(
            loaded.sheets[0].value(10, 1),
            Value::Text("formula & <tag> _x0041_".into())
        );
    }

    #[test]
    fn chunked_single_zip_reader_and_passthrough_deflate_match_contiguous_zip() {
        use std::io::{Cursor, Read};
        let chunk_a = b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><v>1</v></c></row>".repeat(12_000);
        let chunk_b = b"<row r=\"2\"><c r=\"A2\"><v>2</v></c></row>".repeat(12_000);
        let chunk_c = b"</sheetData></worksheet>".to_vec();
        let raw_slices: [&[u8]; 3] = [&chunk_a, &chunk_b, &chunk_c];

        let mut total_crc = 0u32;
        let mut total_len = 0u64;
        let mut comp_chunks = Vec::new();
        // Include an intentional empty chunk to exercise partition_point over zero-length spans.
        comp_chunks.push(Vec::new());
        for (i, slice) in raw_slices.iter().enumerate() {
            let (comp, crc) = deflate_raw_chunk(slice, 2, i + 1 == raw_slices.len()).unwrap();
            total_crc = if total_len == 0 {
                crc
            } else {
                crc32_combine(total_crc, crc, slice.len() as u64)
            };
            total_len += slice.len() as u64;
            comp_chunks.push(comp);
        }

        let mut out = ZipWriter::new(Cursor::new(Vec::new()));
        write_precompressed_chunks_to(
            &mut out,
            "xl/worksheets/sheet1.xml",
            total_crc,
            total_len,
            &comp_chunks,
        )
        .unwrap();
        let mut za = ZipArchive::new(out.finish().unwrap()).unwrap();
        let mut got = Vec::new();
        za.by_name("xl/worksheets/sheet1.xml").unwrap().read_to_end(&mut got).unwrap();
        let mut expected = Vec::with_capacity(total_len as usize);
        for s in raw_slices {
            expected.extend_from_slice(s);
        }
        assert_eq!(got, expected);

        // Verify persistent-pool passthrough parallel deflate on a >1.5 MiB payload.
        let mut out2 = ZipWriter::new(Cursor::new(Vec::new()));
        let sig = write_parallel_deflate_entry_passthrough(
            &mut out2,
            "xl/worksheets/sheet1.xml",
            2,
            Some(expected.len() as u64),
            Some(4),
            |w| {
                w.write_all(&expected)?;
                Ok(true)
            },
        )
        .unwrap()
        .flatten()
        .unwrap();
        assert_eq!(sig, (total_crc, total_len));
        let mut za2 = ZipArchive::new(out2.finish().unwrap()).unwrap();
        let mut got2 = Vec::new();
        za2.by_name("xl/worksheets/sheet1.xml").unwrap().read_to_end(&mut got2).unwrap();
        assert_eq!(got2, expected);
    }

    #[test]
    fn f25_fresh_sst_skips_copy_when_all_needed_exist_and_appends_only_missing() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("f25_sst.xlsx");
        let mut sst_xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><sst xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" count=\"2004\" uniqueCount=\"2004\">",
        );
        // Index 0: rich text (must not be matched as plain)
        sst_xml.push_str("<si><r><t>rich-only</t></r></si>");
        // Index 1: leading-space preserved plain string
        sst_xml.push_str("<si><t xml:space=\"preserve\"> lead</t></si>");
        // Index 2: escaped _x000D_ plain string
        sst_xml.push_str("<si><t>line1_x000D_line2</t></si>");
        // Index 3..2003: thousands of unrelated strings that must not be cloned into existing_plain
        for i in 0..2000u32 {
            sst_xml.push_str(&format!("<si><t>unrelated_{i}</t></si>"));
        }
        // Index 2003: target plain string at the very tail
        sst_xml.push_str("<si><t>tail-hit</t></si></sst>");

        {
            let mut zw = ZipWriter::new(File::create(&zip_path).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file(SST_PART, opts).unwrap();
            zw.write_all(sst_xml.as_bytes()).unwrap();
            zw.finish().unwrap();
        }

        // Case 1: All needed strings already exist in SST_PART -> modified == false, xml empty (zero copy).
        let mut s_hit = Sheet::new("S1");
        s_hit.set(0, 0, Cell { value: Value::Text(" lead".into()), formula: None });
        s_hit.set(1, 0, Cell { value: Value::Text("line1\rline2".into()), formula: None });
        s_hit.set(2, 0, Cell { value: Value::Text("tail-hit".into()), formula: None });
        let mut za = ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
        let built = FreshSst::build(Some(&mut za), SST_PART, &[("xl/worksheets/sheet1.xml", &s_hit)])
            .unwrap()
            .expect("small sheet should produce FreshSst");
        assert!(!built.modified, "all needed strings already existed in SST");
        assert!(built.xml.is_empty(), "unmodified SST must skip copying existing XML");
        assert_eq!(built.xml.capacity(), 0, "unmodified SST must allocate 0 output bytes");
        assert_eq!(built.indices.get(" lead"), Some(&1));
        assert_eq!(built.indices.get("line1\rline2"), Some(&2));
        assert_eq!(built.indices.get("tail-hit"), Some(&2003));

        // Case 2: Mix of existing + missing (including same text as rich-only at index 0) -> appends only missing.
        let mut s_mix = s_hit.clone();
        s_mix.set(3, 0, Cell { value: Value::Text("rich-only".into()), formula: None });
        s_mix.set(4, 0, Cell { value: Value::Text(" brand-new ".into()), formula: None });
        let built2 = FreshSst::build(Some(&mut za), SST_PART, &[("xl/worksheets/sheet1.xml", &s_mix)])
            .unwrap()
            .expect("mixed sheet should produce FreshSst");
        assert!(built2.modified);
        assert_eq!(built2.indices.get(" lead"), Some(&1));
        assert_eq!(built2.indices.get("tail-hit"), Some(&2003));
        assert_eq!(built2.indices.get("rich-only"), Some(&2004));
        assert_eq!(built2.indices.get(" brand-new "), Some(&2005));
        let out_str = String::from_utf8(built2.xml).unwrap();
        assert!(!out_str.contains("count=\"2004\""), "count attr must be stripped when appending");
        assert!(out_str.contains("<si><t>unrelated_1999</t></si>"));
        assert!(out_str.ends_with("<si><t>rich-only</t></si><si><t xml:space=\"preserve\"> brand-new </t></si></sst>"));
    }

    #[test]
    fn orphan_spills_scale_with_spilled_cells_not_arrays_times_cells() {
        let mut sheet = Sheet::new("Sheet1");
        const ARRAYS: u32 = 40_000;
        for r in 0..ARRAYS {
            sheet.spill_shapes.insert(CellRef::new(r, 0), (1, 4));
            for c in 1..4 {
                sheet.spilled.insert(CellRef::new(r, c));
            }
        }
        sheet.spilled.insert(CellRef::new(3, 9));
        sheet.spill_shapes.insert(CellRef::new(5, 8), (0, 0));
        let start = std::time::Instant::now();
        let orphans = orphan_spills(&sheet);
        // The pairwise scan needs billions of comparisons here.
        assert!(start.elapsed() < std::time::Duration::from_secs(5), "{:?}", start.elapsed());
        assert_eq!(orphans, std::collections::HashSet::from([CellRef::new(3, 9)]));
    }

    #[test]
    fn h18_add_dynamic_array_to_xlrichvalue_only_workbook_small_and_large_sheets() {
        for (tag, filler_rows, force_rebuild) in [
            ("small_delta", 0u32, false),
            ("small_rebuild", 0u32, true),
            ("large_delta", 33_000u32, false),
            ("large_rebuild", 33_000u32, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let p1 = dir.path().join(format!("h18_{tag}_v1.xlsx"));
            let p2 = dir.path().join(format!("h18_{tag}_v2.xlsx"));

            // Step 1: Save a workbook with A1==LAMBDA(x,x) (#CALC!), producing XLRICHVALUE-only xl/metadata.xml.
            let mut wb = Workbook::new_blank();
            wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=LAMBDA(x,x)".into()),
                },
            );
            for r in 0..filler_rows {
                wb.sheet_mut(0).set(
                    r,
                    3,
                    Cell {
                        value: Value::Number((r + 1) as f64),
                        formula: None,
                    },
                );
            }
            crate::formula::recalc_all_force(&mut wb);
            assert_eq!(
                wb.sheet(0).value(0, 0),
                Value::Error(crate::formula::ErrKind::Calc)
            );
            crate::xlsx::save_atomic(&p1, &wb).unwrap();

            let meta_v1 =
                String::from_utf8(crate::xlsx::read_part(&p1, "xl/metadata.xml").unwrap()).unwrap();
            assert!(meta_v1.contains("XLRICHVALUE"), "{tag}: v1 metadata must have XLRICHVALUE");
            assert!(!meta_v1.contains("XLDAPR"), "{tag}: v1 metadata must not yet have XLDAPR");

            // Step 2: Reload, add B1==SEQUENCE(3), recalc, and save.
            let mut loaded = crate::xlsx::load(&p1).unwrap();
            assert_eq!(
                loaded.sheet(0).value(0, 0),
                Value::Error(crate::formula::ErrKind::Calc)
            );
            loaded.sheet_mut(0).set(
                0,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SEQUENCE(3)".into()),
                },
            );
            if force_rebuild {
                // Trigger rebuild_from_base path (e.g. a brand new cell style).
                let sid = loaded.styles.intern(crate::style::CellStyle {
                    bold: true,
                    ..Default::default()
                });
                loaded.sheet_mut(0).set_style(0, 2, sid);
            }
            crate::formula::recalc_all_force(&mut loaded);
            assert_eq!(loaded.sheet(0).value(0, 1), Value::Number(1.0));
            assert_eq!(loaded.sheet(0).value(1, 1), Value::Number(2.0));
            assert_eq!(loaded.sheet(0).value(2, 1), Value::Number(3.0));
            crate::xlsx::save_atomic(&p2, &loaded).unwrap();

            // Step 3: Verify xl/metadata.xml has BOTH XLRICHVALUE and XLDAPR.
            let meta_v2 =
                String::from_utf8(crate::xlsx::read_part(&p2, "xl/metadata.xml").unwrap()).unwrap();
            assert!(
                meta_v2.contains("XLRICHVALUE") && meta_v2.contains("XLDAPR"),
                "{tag}: v2 metadata must contain both XLRICHVALUE and XLDAPR: {meta_v2}"
            );

            // Step 4: Reload + recalc -> B1:B3 must be [1, 2, 3] (NOT #SPILL!) and A1 stays #CALC!.
            let mut reopened = crate::xlsx::load(&p2).unwrap();
            crate::formula::recalc_all_force(&mut reopened);
            assert_eq!(
                reopened.sheet(0).value(0, 0),
                Value::Error(crate::formula::ErrKind::Calc),
                "{tag}: A1 must stay #CALC!"
            );
            assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(1.0), "{tag}: B1");
            assert_eq!(reopened.sheet(0).value(1, 1), Value::Number(2.0), "{tag}: B2");
            assert_eq!(reopened.sheet(0).value(2, 1), Value::Number(3.0), "{tag}: B3");
            assert_eq!(
                reopened.sheet(0).spill_shapes.get(&CellRef::new(0, 1)),
                Some(&(3, 1)),
                "{tag}: B1 spill shape must survive round-trip"
            );
        }

        // Direct guard check: write_band_rows_streaming with cm_index = None must omit spilled tails.
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(3)".into()),
            },
        );
        crate::formula::recalc_all_force(&mut wb);
        let sheet = wb.sheet(0);
        let arrays = valid_arrays_map(sheet);
        let direct_xf = vec![Some(0u16)];
        let fnames = crate::collect_formula_names(&wb);
        let mut buf = Vec::new();
        write_band_rows_streaming(
            &mut buf,
            None,
            sheet,
            &arrays,
            None,
            &direct_xf,
            None,
            &[],
            &[],
            0,
            5,
            None,
            &fnames,
            "",
            None,
            &omitted_spills(sheet, &arrays, None),
        )
        .unwrap();
        let xml = String::from_utf8(buf).unwrap();
        assert!(xml.contains("r=\"B1\""), "anchor B1 must be written: {xml}");
        assert!(
            !xml.contains("r=\"B2\"") && !xml.contains("r=\"B3\""),
            "streaming writer with cm_index=None must omit dynamic spilled tails: {xml}"
        );
    }

    #[test]
    fn c2b_rebuild_from_base_strips_noncanonical_calc_chain_when_invalidate_chain_declines() {
        for manual in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join(format!("c2b_base_{manual}.xlsx"));
            let out = dir.path().join(format!("c2b_out_{manual}.xlsx"));
            let mut seed = Workbook::new_blank();
            seed.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(2.0),
                    formula: Some("=1+1".into()),
                },
            );
            crate::xlsx::save_atomic(&base, &seed).unwrap();

            // Create a non-canonical calcChain setup where `delta::invalidate_chain` returns Ok(None):
            // 1) Orphan xl/calcChain.xml with no rel pointing to it, AND
            // 2) A /calcChain rel pointing to xl/calculation/altChain.xml whose ContentType Override is missing.
            let rels_name = "xl/_rels/workbook.xml.rels";
            let ct_name = "[Content_Types].xml";
            let alt_chain = "xl/calculation/altChain.xml";
            let std_chain = "xl/calcChain.xml";
            let rels = String::from_utf8(crate::xlsx::read_part(&base, rels_name).unwrap())
                .unwrap()
                .replace(
                    "</Relationships>",
                    r#"<Relationship Id="rIdCalc" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/calcChain" Target="calculation/altChain.xml"/></Relationships>"#,
                );
            let types = String::from_utf8(crate::xlsx::read_part(&base, ct_name).unwrap())
                .unwrap()
                .replace(
                    "</Types>",
                    r#"<Override PartName="/xl/calcChain.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.calcChain+xml"/></Types>"#,
                );
            let wb_xml_orig =
                String::from_utf8(crate::xlsx::read_part(&base, "xl/workbook.xml").unwrap())
                    .unwrap();
            let calc_pr_tag = if manual {
                r#"<calcPr calcId="191029" calcMode="manual"/>"#
            } else {
                r#"<calcPr calcId="191029"/>"#
            };
            let wb_xml = if let Some(start) = wb_xml_orig.find("<calcPr") {
                let end = wb_xml_orig[start..].find("/>").unwrap() + start + 2;
                format!("{}{calc_pr_tag}{}", &wb_xml_orig[..start], &wb_xml_orig[end..])
            } else {
                wb_xml_orig.replace("</workbook>", &format!("{calc_pr_tag}</workbook>"))
            };
            let chain_xml = br#"<calcChain xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><c r="A1" i="1"/></calcChain>"#;
            crate::fixups::write_parts(
                &base,
                &[
                    (rels_name.into(), rels.into_bytes()),
                    (ct_name.into(), types.into_bytes()),
                    ("xl/workbook.xml".into(), wb_xml.into_bytes()),
                    (alt_chain.into(), chain_xml.to_vec()),
                    (std_chain.into(), chain_xml.to_vec()),
                ],
            )
            .unwrap();

            {
                let mut z = ZipArchive::new(File::open(&base).unwrap()).unwrap();
                assert!(
                    crate::xlsx::delta::invalidate_chain(&mut z, manual)
                        .unwrap()
                        .is_none(),
                    "precondition: delta::invalidate_chain must decline this non-canonical base"
                );
            }

            let mut wb = crate::xlsx::load(&base).unwrap();
            wb.calc_manual = manual;
            wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(5.0),
                    formula: Some("=2+3".into()),
                },
            );

            rebuild_from_base(&base, &out, &wb).unwrap();
            assert!(
                crate::xlsx::read_part(&out, std_chain).is_none(),
                "orphan xl/calcChain.xml must be removed"
            );
            assert!(
                crate::xlsx::read_part(&out, alt_chain).is_none(),
                "custom /calcChain target must be removed"
            );
            let out_rels =
                String::from_utf8(crate::xlsx::read_part(&out, rels_name).unwrap()).unwrap();
            assert!(!out_rels.contains("/calcChain"), "{out_rels}");
            let out_ct = String::from_utf8(crate::xlsx::read_part(&out, ct_name).unwrap()).unwrap();
            assert!(!out_ct.contains("calcChain"), "{out_ct}");
            let out_wb =
                String::from_utf8(crate::xlsx::read_part(&out, "xl/workbook.xml").unwrap())
                    .unwrap();
            assert!(out_wb.contains(r#"calcId="0""#), "{out_wb}");
            if manual {
                assert!(!out_wb.contains(r#"fullCalcOnLoad="1""#), "{out_wb}");
            } else {
                assert!(out_wb.contains(r#"fullCalcOnLoad="1""#), "{out_wb}");
            }
        }
    }

    #[test]
    fn c1_slim_style_compaction_preserves_pivot_and_external_pivot_num_fmts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c1_pivot_numfmt_slim.xlsx");

        // Build 25 bloated XFs + custom numFmts:
        // - 164 & 180: unused bloated formats (should be pruned)
        // - 165: used by untouched imported pivotTable1 dataField (`"¥"#,##0.00`)
        // - 172: used by untouched pivotCacheDefinition1 cacheField AND external pivotTable2 (`0.000%`)
        // - 166: live cell format (`#,##0.0`) on Sheet2 (should be allocated above preserved max 172)
        let mut xfs = String::from(r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>"#);
        for _ in 1..=22 {
            xfs.push_str(r#"<xf numFmtId="164" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#);
        }
        // xf=23: `"¥"#,##0.00` (165), xf=24: `#,##0.0` (166)
        xfs.push_str(r#"<xf numFmtId="165" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#);
        xfs.push_str(r#"<xf numFmtId="166" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#);

        let styles_xml = format!(
            r##"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="5">
    <numFmt numFmtId="164" formatCode="0.00000"/>
    <numFmt numFmtId="165" formatCode="&quot;¥&quot;#,##0.00"/>
    <numFmt numFmtId="166" formatCode="#,##0.0"/>
    <numFmt numFmtId="172" formatCode="0.000%"/>
    <numFmt numFmtId="180" formatCode="0.000000"/>
  </numFmts>
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="25">{xfs}</cellXfs>
  <cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles>
  <dxfs count="0"/>
  <tableStyles count="0" defaultTableStyle="TableStyleMedium2" defaultPivotStyle="PivotStyleLight16"/>
</styleSheet>"##
        );

        let parts: Vec<(&str, String)> = vec![
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet3.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/connections.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.connections+xml"/>
  <Override PartName="/xl/pivotTables/pivotTable1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml"/>
  <Override PartName="/xl/pivotCache/pivotCacheDefinition1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml"/>
  <Override PartName="/xl/pivotCache/pivotCacheRecords1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheRecords+xml"/>
  <Override PartName="/xl/pivotTables/pivotTable2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml"/>
  <Override PartName="/xl/pivotCache/pivotCacheDefinition2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml"/>
</Types>"#.into(),
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="透视表" sheetId="1" r:id="rId1"/>
    <sheet name="源数据" sheetId="2" r:id="rId2"/>
    <sheet name="外部透视" sheetId="3" r:id="rId3"/>
  </sheets>
  <pivotCaches>
    <pivotCache cacheId="1" r:id="rId5"/>
    <pivotCache cacheId="2" r:id="rId6"/>
  </pivotCaches>
</workbook>"#.into(),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="pivotCache/pivotCacheDefinition1.xml"/>
  <Relationship Id="rId6" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="pivotCache/pivotCacheDefinition2.xml"/>
  <Relationship Id="rId7" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/connections" Target="connections.xml"/>
</Relationships>"#.into(),
            ),
            ("xl/styles.xml", styles_xml),
            (
                "xl/connections.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<connections xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <connection id="1" name="ExternalModel" type="5"/>
</connections>"#.into(),
            ),
            (
                "xl/worksheets/_rels/sheet1.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotTable" Target="../pivotTables/pivotTable1.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:B3"/>
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>部门</t></is></c><c r="B1" t="inlineStr"><is><t>求和项:金额</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>研发</t></is></c><c r="B2" s="23"><v>1200</v></c></row>
    <row r="3"><c r="A3" t="inlineStr"><is><t>总计</t></is></c><c r="B3" s="23"><v>1200</v></c></row>
  </sheetData>
</worksheet>"#.into(),
            ),
            (
                "xl/worksheets/sheet2.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:C3"/>
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>部门</t></is></c><c r="B1" t="inlineStr"><is><t>金额</t></is></c><c r="C1" t="inlineStr"><is><t>比率</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>研发</t></is></c><c r="B2" s="23"><v>500</v></c><c r="C2" s="24"><v>12.5</v></c></row>
    <row r="3"><c r="A3" t="inlineStr"><is><t>研发</t></is></c><c r="B3" s="23"><v>700</v></c><c r="C3" s="24"><v>25.5</v></c></row>
  </sheetData>
</worksheet>"#.into(),
            ),
            (
                "xl/worksheets/_rels/sheet3.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotTable" Target="../pivotTables/pivotTable2.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/worksheets/sheet3.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:B2"/>
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>指标</t></is></c><c r="B1" t="inlineStr"><is><t>占比</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>华东</t></is></c><c r="B2"><v>0.125</v></c></row>
  </sheetData>
</worksheet>"#.into(),
            ),
            (
                "xl/pivotTables/_rels/pivotTable1.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="../pivotCache/pivotCacheDefinition1.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/pivotCache/_rels/pivotCacheDefinition1.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheRecords" Target="pivotCacheRecords1.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/pivotCache/pivotCacheDefinition1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<pivotCacheDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" r:id="rId1" createdVersion="5" refreshedVersion="5" minRefreshableVersion="3" recordCount="2">
  <cacheSource type="worksheet"><worksheetSource ref="A1:C3" sheet="源数据"/></cacheSource>
  <cacheFields count="3">
    <cacheField name="部门" numFmtId="0"><sharedItems count="1"><s v="研发"/></sharedItems></cacheField>
    <cacheField name="金额" numFmtId="165"><sharedItems containsSemiMixedTypes="0" containsString="0" containsNumber="1" minValue="500" maxValue="700"/></cacheField>
    <cacheField name="比率" numFmtId="172"><sharedItems containsSemiMixedTypes="0" containsString="0" containsNumber="1" minValue="12.5" maxValue="25.5"/></cacheField>
  </cacheFields>
</pivotCacheDefinition>"#.into(),
            ),
            (
                "xl/pivotCache/pivotCacheRecords1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<pivotCacheRecords xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2">
  <r><x v="0"/><n v="500"/><n v="12.5"/></r>
  <r><x v="0"/><n v="700"/><n v="25.5"/></r>
</pivotCacheRecords>"#.into(),
            ),
            (
                "xl/pivotTables/pivotTable1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<pivotTableDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="PivotTable1" cacheId="1" dataCaption="值">
  <location ref="A1:B3" firstHeaderRow="1" firstDataRow="1" firstDataCol="1"/>
  <pivotFields count="3">
    <pivotField axis="axisRow" showAll="0"><items count="2"><item x="0"/><item t="default"/></items></pivotField>
    <pivotField dataField="1" showAll="0"/>
    <pivotField showAll="0"/>
  </pivotFields>
  <rowFields count="1"><field x="0"/></rowFields>
  <rowItems count="2"><i><x/></i><i t="grand"><x/></i></rowItems>
  <colItems count="1"><i/></colItems>
  <dataFields count="1"><dataField name="求和项:金额" fld="1" subtotal="sum" numFmtId="165"/></dataFields>
</pivotTableDefinition>"#.into(),
            ),
            (
                "xl/pivotTables/_rels/pivotTable2.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="../pivotCache/pivotCacheDefinition2.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/pivotCache/pivotCacheDefinition2.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<pivotCacheDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" createdVersion="5" refreshedVersion="5" minRefreshableVersion="3">
  <cacheSource type="external" connectionId="1"/>
  <cacheFields count="2">
    <cacheField name="指标" numFmtId="0"/>
    <cacheField name="占比" numFmtId="172"/>
  </cacheFields>
</pivotCacheDefinition>"#.into(),
            ),
            (
                "xl/pivotTables/pivotTable2.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<pivotTableDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="ExternalPivot1" cacheId="2" dataCaption="值">
  <location ref="A1:B2" firstHeaderRow="1" firstDataRow="1" firstDataCol="1"/>
  <pivotFields count="2">
    <pivotField axis="axisRow" showAll="0"/>
    <pivotField dataField="1" showAll="0"/>
  </pivotFields>
  <rowFields count="1"><field x="0"/></rowFields>
  <dataFields count="1"><dataField name="占比" fld="1" numFmtId="172"/></dataFields>
</pivotTableDefinition>"#.into(),
            ),
        ];

        {
            let mut zw = ZipWriter::new(File::create(&path).unwrap());
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, body) in &parts {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(body.as_bytes()).unwrap();
            }
            zw.finish().unwrap();
        }

        let mut wb = crate::xlsx::load(&path).expect("load pivot workbook");
        assert_eq!(wb.pivots.len(), 1);
        assert_eq!(wb.external_pivots.len(), 1);
        assert!(!wb.pivots[0].needs_rebuild(&wb));
        assert_eq!(
            wb.pivots[0].options.val_ext[0].num_format.as_deref(),
            Some("\"¥\"#,##0.00")
        );

        let analysis = crate::workbook_slim::analyze_workbook_with_disk(&wb);
        assert!(analysis.disk_xf_bloat > 15);
        let opts = crate::workbook_slim::SlimOptions {
            clean_ghost_ranges: false,
            clean_broken_names: false,
            clean_unreferenced_names: false,
            clean_styles: true,
            compress_images: false,
            dedup_media: false,
            clean_orphan_cell_images: false,
            ..Default::default()
        };
        let intent = crate::workbook_slim::build_slim_intent(&wb, &analysis, &opts, &[]);
        crate::tx::WorkbookTx::execute_with_label(
            &mut wb,
            crate::tx::TxIntent::WorkbookSlim(Box::new(intent)),
            Some("slim".into()),
            (0, 0, 0),
        )
        .unwrap();
        assert!(wb.save_compaction.styles);

        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        receipt.adopt_document(&mut wb, &path, true);

        let out_styles =
            String::from_utf8(crate::xlsx::read_part(&path, STYLES_PART).unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&out_styles).unwrap();
        let num_fmts: BTreeMap<u16, String> = doc
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "numFmts")
            .unwrap()
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "numFmt")
            .map(|n| {
                (
                    n.attribute("numFmtId").unwrap().parse::<u16>().unwrap(),
                    n.attribute("formatCode").unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(num_fmts.get(&165).map(String::as_str), Some("\"¥\"#,##0.00"));
        assert_eq!(num_fmts.get(&172).map(String::as_str), Some("0.000%"));
        assert!(!num_fmts.contains_key(&164), "unused 164 should be pruned: {num_fmts:?}");
        assert!(!num_fmts.contains_key(&180), "unused 180 should be pruned: {num_fmts:?}");
        let cell_fmt_id = num_fmts
            .iter()
            .find_map(|(&id, code)| (code == "#,##0.0").then_some(id))
            .expect("live cell custom format must be present");
        assert!(
            cell_fmt_id > 172,
            "new custom numFmtId must allocate above preserved max 172, got {cell_fmt_id}"
        );

        let cell_xfs_count = doc
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "cellXfs")
            .unwrap()
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "xf")
            .count();
        assert!(
            cell_xfs_count <= 5,
            "cellXfs should still be compacted (<=5), got {cell_xfs_count}"
        );

        // Reload and verify untouched PivotTable + ExternalPivot + live cell formats survive 100%
        let reloaded = crate::xlsx::load(&path).expect("reload slimmed pivot workbook");
        assert_eq!(reloaded.pivots.len(), 1);
        assert_eq!(
            reloaded.pivots[0].options.val_ext[0]
                .num_format
                .as_deref(),
            Some("\"¥\"#,##0.00"),
            "untouched imported PivotTable custom number format must survive style compaction"
        );
        assert_eq!(reloaded.external_pivots.len(), 1);
        assert_eq!(
            reloaded.styles.get(reloaded.sheets[1].style_of(1, 1)).format,
            "\"¥\"#,##0.00"
        );
        assert_eq!(
            reloaded.styles.get(reloaded.sheets[1].style_of(1, 2)).format,
            "#,##0.0"
        );
    }

    #[test]
    fn style_compaction_keeps_prefixed_and_extension_namespaces_well_formed() {
        const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        const XR9: &str = "http://schemas.microsoft.com/office/spreadsheetml/2016/revision9";
        let dir = tempfile::tempdir().unwrap();
        for prefixed in [false, true] {
            let path = dir.path().join(format!("ns_{prefixed}.xlsx"));
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(0, 0, crate::Cell { value: Value::Number(1.0), formula: None });
            crate::xlsx::save_atomic(&path, &wb).unwrap();
            // Same content as Excel (default namespace + `xr9:`) and as .NET tools (`x:` everywhere).
            let body = r#"<fonts count="1"><font><sz val="11"/></font></fonts><fills count="1"><fill><patternFill patternType="none"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf/></cellStyleXfs><cellXfs count="1"><xf/></cellXfs><dxfs count="1"><dxf><font><b/></font></dxf></dxfs><tableStyles count="1"><tableStyle name="T1" pivot="0" count="0" xr9:uid="{00000000-0011-0000-FFFF-FFFF00000000}"/></tableStyles>"#;
            let decl = format!(r#"xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="xr9" xmlns:xr9="{XR9}""#);
            let styles = if prefixed {
                let body = body.replace("</", "\u{1}").replace('<', "<x:").replace('\u{1}', "</x:");
                format!(r#"<x:styleSheet xmlns:x="{MAIN}" {decl}>{body}</x:styleSheet>"#)
            } else {
                format!(r#"<styleSheet xmlns="{MAIN}" {decl}>{body}</styleSheet>"#)
            };
            roxmltree::Document::parse(&styles).unwrap();
            let mut src = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
            let patched = dir.path().join(format!("ns_{prefixed}_src.xlsx"));
            let mut out = ZipWriter::new(File::create(&patched).unwrap());
            for i in 0..src.len() {
                let mut part = src.by_index(i).unwrap();
                let name = part.name().unwrap().into_owned();
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut part, &mut data).unwrap();
                if name == STYLES_PART {
                    data = styles.clone().into_bytes();
                }
                out.start_file(name, SimpleFileOptions::default()).unwrap();
                out.write_all(&data).unwrap();
            }
            out.finish().unwrap();

            let mut wb = crate::xlsx::load(&patched).unwrap();
            wb.save_compaction.styles = true;
            wb.dirty = true;
            wb.sheets[0].set(1, 0, crate::Cell { value: Value::Number(2.0), formula: None });
            crate::xlsx::save_atomic(&patched, &wb).unwrap();
            let saved =
                String::from_utf8(crate::xlsx::read_part(&patched, STYLES_PART).unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&saved)
                .unwrap_or_else(|e| panic!("prefixed={prefixed}: {e}\n{saved}"));
            let find = |name: &str| doc.descendants().find(|n| n.has_tag_name((MAIN, name)));
            assert!(find("dxf").is_some(), "{saved}");
            assert!(find("tableStyle").unwrap().attribute((XR9, "uid")).is_some(), "{saved}");
            assert_eq!(crate::xlsx::load(&patched).unwrap().sheets[0].value(1, 0), Value::Number(2.0));
        }
    }

    #[test]
    fn c2_slim_style_compaction_strips_default_mapped_col_styles_and_keeps_valid_xfs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c2_col_style_compaction.xlsx");

        // Build xl/styles.xml with 27 XFs:
        // - xf 0..=25 are all identical to default Normal (load to sid == 0)
        // - xf 26 is bold + RGB fill (loads to non-zero sid)
        let mut xfs = String::new();
        for _ in 0..=25 {
            xfs.push_str(r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>"#);
        }
        xfs.push_str(
            r#"<xf numFmtId="0" fontId="1" fillId="2" borderId="0" xfId="0" applyFont="1" applyFill="1"/>"#,
        );

        let styles_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="2">
    <font><sz val="11"/><color rgb="FF000000"/></font>
    <font><b/><sz val="11"/><color rgb="FF000000"/><name val="Calibri"/></font>
  </fonts>
  <fills count="3">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFFFEEAA"/></patternFill></fill>
  </fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="27">{xfs}</cellXfs>
  <cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles>
</styleSheet>"#
        );

        let parts: Vec<(&str, String)> = vec![
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>"#.into(),
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Sheet1" sheetId="1" r:id="rId1"/>
    <sheet name="Sheet2" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#.into(),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#.into(),
            ),
            ("xl/styles.xml", styles_xml),
            (
                "xl/worksheets/sheet1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:R2"/>
  <cols>
    <col min="1" max="10" width="14" customWidth="1" style="25"/>
    <col min="11" max="15" style="25"/>
    <col min="16" max="18" width="18" customWidth="1" style="26"/>
    <col min="19" max="16384" width="9" style="25"/>
  </cols>
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>ok</t></is></c><c r="P1" s="26"><v>42</v></c></row>
  </sheetData>
</worksheet>"#.into(),
            ),
            (
                "xl/worksheets/sheet2.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1"/>
  <cols>
    <col min="1" max="10" style="25"/>
  </cols>
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>plain</t></is></c></row>
  </sheetData>
</worksheet>"#.into(),
            ),
        ];

        {
            let mut zw = ZipWriter::new(File::create(&path).unwrap());
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, body) in &parts {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(body.as_bytes()).unwrap();
            }
            zw.finish().unwrap();
        }

        let mut wb = crate::xlsx::load(&path).expect("load workbook with default-mapped col styles");
        assert!(
            !wb.sheets[0].col_styles.contains_key(&0),
            "xf=25 maps to sid==0 and must not be stored in sheet.col_styles"
        );
        assert!(
            wb.sheets[0].col_styles.contains_key(&15),
            "xf=26 is non-default and must be stored in sheet.col_styles"
        );
        assert!(wb.sheets[1].col_styles.is_empty());

        let analysis = crate::workbook_slim::analyze_workbook_with_disk(&wb);
        let opts = crate::workbook_slim::SlimOptions {
            clean_ghost_ranges: false,
            clean_broken_names: false,
            clean_unreferenced_names: false,
            clean_styles: true,
            compress_images: false,
            dedup_media: false,
            clean_orphan_cell_images: false,
            ..Default::default()
        };
        let intent = crate::workbook_slim::build_slim_intent(&wb, &analysis, &opts, &[]);
        crate::tx::WorkbookTx::execute_with_label(
            &mut wb,
            crate::tx::TxIntent::WorkbookSlim(Box::new(intent)),
            Some("slim".into()),
            (0, 0, 0),
        )
        .unwrap();
        assert!(wb.save_compaction.styles);

        let receipt = crate::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        receipt.adopt_document(&mut wb, &path, true);

        let out_styles =
            String::from_utf8(crate::xlsx::read_part(&path, STYLES_PART).unwrap()).unwrap();
        let styles_doc = roxmltree::Document::parse(&out_styles).unwrap();
        let xf_count = styles_doc
            .root_element()
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "cellXfs")
            .unwrap()
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "xf")
            .count();
        assert!(xf_count <= 4, "expected compacted cellXfs <= 4, got {xf_count}");

        for part in ["xl/worksheets/sheet1.xml", "xl/worksheets/sheet2.xml"] {
            let xml = String::from_utf8(crate::xlsx::read_part(&path, part).unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&xml).unwrap();
            for cols in doc
                .root_element()
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "cols")
            {
                let col_nodes: Vec<_> = cols
                    .children()
                    .filter(|n| n.is_element() && n.tag_name().name() == "col")
                    .collect();
                assert!(!col_nodes.is_empty(), "{part}: empty <cols/> is invalid OOXML: {xml}");
                for col in col_nodes {
                    if let Some(st) = col.attribute("style") {
                        let idx: usize = st.parse().expect("numeric col style");
                        assert!(
                            idx < xf_count,
                            "{part}: out-of-bounds <col style=\"{idx}\"/> >= cellXfs count {xf_count} in {xml}"
                        );
                    }
                    let only_min_max = col
                        .attributes()
                        .all(|a| matches!(a.name(), "min" | "max"));
                    assert!(!only_min_max, "{part}: bare <col min max/> must be pruned: {xml}");
                }
            }
        }

        let s2_xml =
            String::from_utf8(crate::xlsx::read_part(&path, "xl/worksheets/sheet2.xml").unwrap())
                .unwrap();
        assert!(
            !s2_xml.contains("<cols"),
            "sheet2 had only default-mapped style-only <col>; entire <cols> must be pruned: {s2_xml}"
        );

        let reloaded = crate::xlsx::load(&path).expect("reload compacted sheet");
        assert_eq!(reloaded.sheets[0].col_styles.get_value(0), None);
        let p_sid = reloaded.sheets[0]
            .col_styles
            .get_value(15)
            .expect("styled col P must keep its non-default style after compaction");
        assert_ne!(p_sid, 0);
        assert!(reloaded.styles.get(p_sid).bold);
        assert_eq!(reloaded.styles.get(p_sid).fill, Some([0xFF, 0xEE, 0xAA]));
        assert!(reloaded.sheets[0].cols.custom_size_at(0).is_some());
        assert!(reloaded.sheets[0].cols.custom_size_at(15).is_some());
    }

    #[test]
    fn h3_xml_check_state_rejects_illegal_xml10_chars_across_chunks() {
        let padding = "0123456789abcdef0123456789abcdef";
        for bad in [
            format!("<worksheet><c>{padding}\x00</c></worksheet>"),
            format!("<worksheet><c>{padding}\x0B</c></worksheet>"),
            format!("<worksheet><c>{padding}\x0C</c></worksheet>"),
            format!("<worksheet><c>{padding}\x1F</c></worksheet>"),
            format!("<worksheet><c>{padding}\u{FFFE}</c></worksheet>"),
            format!("<worksheet><c>{padding}\u{FFFF}</c></worksheet>"),
        ] {
            let mut whole = XmlCheckState::new_document();
            whole.feed(bad.as_bytes());
            assert!(!whole.finish_document(Some("worksheet")), "must reject whole: {bad:?}");

            // Feed 2 bytes at a time so 3-byte U+FFFE / U+FFFF cross chunk boundaries.
            let mut chunked = XmlCheckState::new_document();
            for chunk in bad.as_bytes().chunks(2) {
                chunked.feed(chunk);
            }
            assert!(!chunked.finish_document(Some("worksheet")), "must reject chunked: {bad:?}");
        }

        let ok = "\u{feff}<worksheet><c>财务报表\t\n\r正常数据0123456789abcdef</c></worksheet>";
        let mut st = XmlCheckState::new_document();
        for chunk in ok.as_bytes().chunks(4) {
            st.feed(chunk);
        }
        assert!(st.finish_document(Some("worksheet")), "valid CJK + BOM + whitespace must pass");
        let ok_no_bom = ok.trim_start_matches('\u{feff}');
        let mut st2 = XmlCheckState::new_document();
        for chunk in ok_no_bom.as_bytes().chunks(2) {
            st2.feed(chunk);
        }
        assert!(st2.finish_document(Some("worksheet")), "2-byte chunked valid CJK + whitespace must pass");
    }

    #[test]
    fn l1_declare_sst_supports_prefixed_and_self_closing_manifests() {
        use super::super::dynamic::{RELS, TYPES};
        let mut rels_pfx = r#"<r:Relationships xmlns:r="http://schemas.openxmlformats.org/package/2006/relationships"><r:Relationship Id="rId1" Type="http://example.com/ws" Target="worksheets/sheet1.xml"/></r:Relationships>"#.to_string();
        declare_sst(&mut rels_pfx, RELS).unwrap();
        assert!(rels_pfx.contains("<r:Relationship Id=\"rId2\""), "{rels_pfx}");
        assert!(rels_pfx.contains("Target=\"sharedStrings.xml\""), "{rels_pfx}");
        roxmltree::Document::parse(&rels_pfx).expect("prefixed sst rels must parse");
        // Idempotent when already declared.
        let snap = rels_pfx.clone();
        declare_sst(&mut rels_pfx, RELS).unwrap();
        assert_eq!(rels_pfx, snap);

        let mut rels_empty = r#"<r:Relationships xmlns:r="http://schemas.openxmlformats.org/package/2006/relationships"/>"#.to_string();
        declare_sst(&mut rels_empty, RELS).unwrap();
        assert!(rels_empty.contains("<r:Relationship Id=\"rId1\""), "{rels_empty}");
        assert!(rels_empty.ends_with("</r:Relationships>"), "{rels_empty}");
        roxmltree::Document::parse(&rels_empty).expect("self-closing sst rels must parse");

        let mut ct_pfx = r#"<ct:Types xmlns:ct="http://schemas.openxmlformats.org/package/2006/content-types"><ct:Default Extension="xml" ContentType="application/xml"/></ct:Types>"#.to_string();
        declare_sst(&mut ct_pfx, TYPES).unwrap();
        assert!(ct_pfx.contains("<ct:Override PartName=\"/xl/sharedStrings.xml\""), "{ct_pfx}");
        roxmltree::Document::parse(&ct_pfx).expect("prefixed sst Types must parse");

        let mut ct_empty = r#"<ct:Types xmlns:ct="http://schemas.openxmlformats.org/package/2006/content-types"/>"#.to_string();
        declare_sst(&mut ct_empty, TYPES).unwrap();
        assert!(ct_empty.contains("<ct:Override PartName=\"/xl/sharedStrings.xml\""), "{ct_empty}");
        assert!(ct_empty.ends_with("</ct:Types>"), "{ct_empty}");
        roxmltree::Document::parse(&ct_empty).expect("self-closing sst Types must parse");

        let mut invalid = "<Other/>".to_string();
        assert!(declare_sst(&mut invalid, RELS).is_err());
        assert!(declare_sst(&mut invalid, TYPES).is_err());
    }
}

#[cfg(test)]
#[path = "xlsx_fresh/m5p2c_grid.rs"]
mod m5p2c_grid;

#[cfg(test)]
#[path = "xlsx_fresh/m5p2e.rs"]
mod m5p2e;
