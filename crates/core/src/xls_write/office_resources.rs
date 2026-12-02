//! Serialize source character resources into the Office writer's own BIFF
//! font and string tables. Existing font IDs and unaffected SST IDs stay valid.
use super::{
    FontRecords, StringFormat, Tables, XlsSst, office_stream::Layout, text_resources::PhoneticBytes,
};
use crate::{
    model::{CellRef, Workbook},
    xls_read::parse_sst_full,
};
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};

pub(crate) fn restore_provider_characters(
    stream: &[u8],
    book: &Workbook,
    mut wanted: HashSet<(usize, CellRef)>,
    verified_header: Option<(usize, usize)>,
) -> Result<Vec<u8>> {
    let layout = Layout::read(stream, verified_header)?;
    ensure!(
        layout
            .sheets
            .iter()
            .map(String::as_str)
            .eq(book.sheets.iter().map(|s| s.name.as_str())),
        "转换后的工作表顺序或名称与字符来源不符"
    );
    let (start, len) = layout.sst;
    let (mut original, _) = parse_sst_full(stream, start, len);
    ensure!(!original.incomplete, "无法完整读取转换后的共享字符串表");
    let total = u32::from_le_bytes(
        stream
            .get(start..start + 4)
            .context("缺少共享字符串引用数")?
            .try_into()?,
    );
    ensure!(
        usize::try_from(total)? == layout.labels.len(),
        "共享字符串引用清单不完整"
    );

    let mut tables = Tables::new();
    tables.base_fonts = u16::try_from(layout.fonts.len())?;
    tables.fonts = FontRecords::from_existing(&layout.fonts);
    // XFs and drawing objects may also reference this palette. Reuse only
    // exact existing colors, without assigning a new color to any global slot.
    if let Some(bytes) = &layout.palette {
        ensure!(
            bytes.len() == 226 && bytes[..2] == 56u16.to_le_bytes(),
            "转换后的 BIFF 调色板不完整"
        );
        for (slot, rgba) in tables.palette.colors[8..]
            .iter_mut()
            .zip(bytes[2..].chunks_exact(4))
        {
            slot.copy_from_slice(&rgba[..3]);
        }
    }
    tables.palette.used.fill(true);

    let mut sst = XlsSst {
        entries: original.texts.iter().map(AsRef::as_ref).collect(),
        total_refs: total,
        ..Default::default()
    };
    for (index, fmt) in original.formats.drain() {
        sst.formats.insert(
            u32::try_from(index)?,
            StringFormat {
                runs: fmt.runs.into(),
                phonetics: fmt.extension.map(PhoneticBytes::from_record).transpose()?,
            },
        );
    }
    let mut indices: Vec<_> = layout.labels.iter().map(|l| l.index).collect();
    // If an unaffected cell consumes this ID, its entry must stay byte-equivalent.
    // When every consumer needs changing, the first desired format can reuse that ID.
    let mut keep: HashSet<u32> = HashSet::new();
    let mut changes = Vec::with_capacity(wanted.len());
    for (slot, label) in layout.labels.iter().enumerate() {
        let pos = CellRef::new(u32::from(label.row), u32::from(label.col));
        let text = *sst
            .entries
            .get(label.index as usize)
            .context("LABELSST 索引超出范围")?;
        if !wanted.remove(&(label.sheet, pos)) {
            keep.insert(label.index);
            continue;
        }
        let sheet = &book.sheets[label.sheet];
        let view = sheet
            .get_view(pos.row, pos.col)
            .context("来源文字单元格不存在")?;
        let literal = view.literal_text().context("来源单元格不再是文字常量")?;
        ensure!(
            literal.as_ref() == text,
            "{}!{} 的转换后文字与模型不符",
            sheet.name,
            crate::model::cell_name(pos.row, pos.col)
        );
        let source = literal.biff_text().context("字符来源缺失")?;
        let rich = sheet.rich.get(&(pos.row, pos.col)).map(Vec::as_slice);
        let format =
            StringFormat::from_source(&mut tables, text, source, rich, book.styles.get(0))?;
        changes.push((slot, label.index, format));
    }
    ensure!(wanted.is_empty(), "转换后缺少待恢复字符格式的文字常量");
    ensure!(
        !tables.palette.approximated,
        "转换后的调色板无法精确保留文字颜色"
    );

    let mut variants = HashMap::new();
    for (slot, old, fmt) in changes {
        let candidate = (old, fmt);
        let assigned = if let Some(&id) = variants.get(&candidate) {
            id
        } else {
            let id = if keep.insert(old) {
                old
            } else {
                let id = u32::try_from(sst.entries.len())?;
                sst.entries.push(sst.entries[old as usize]);
                id
            };
            sst.formats.insert(id, candidate.1.clone());
            variants.insert(candidate, id);
            id
        };
        indices[slot] = assigned;
    }
    ensure!(
        sst.entries.len() <= total as usize,
        "共享字符串表超出引用总数"
    );
    let mut bytes = Vec::new();
    let mut starts = Vec::with_capacity(sst.entries.len());
    sst.write_indexed(&mut bytes, |entry, record| starts.push((entry, record)));
    layout.write(stream, &tables.fonts.added, &bytes, &starts, &indices)
}
