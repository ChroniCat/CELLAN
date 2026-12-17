//! BIFF8 cell notes. OfficeArt is a single logical drawing stream per sheet:
//! ClientData is followed by a BIFF Obj, and ClientTextbox by a BIFF TxO.
use super::{
    CONTINUE, MAX_BIFF_BODY, begin_rec, end_rec, push_u16, push_u32, push_unicode_str, rec,
    write_continued_chars,
};
use crate::model::{CellRef, Sheet, Workbook};
use crate::notes::Note;
use anyhow::{Result, ensure};

const DRAWING_GROUP: u16 = 0x00eb;
const DRAWING: u16 = 0x00ec;
const CLUSTER_SIZE: u32 = 1024;

struct Drawing {
    id: u16,
    first_shape: u32,
    shapes: u32, // includes the group shape
}

pub(super) struct NoteDrawings {
    sheets: Vec<Option<Drawing>>,
}

impl NoteDrawings {
    pub(super) fn new(book: &Workbook) -> Result<Self> {
        let mut sheets = Vec::with_capacity(book.sheets.len());
        let mut next_cluster = 1;
        let mut id = 0u16;
        for sheet in &book.sheets {
            if sheet.notes.is_empty() {
                sheets.push(None);
                continue;
            }
            ensure!(
                sheet.notes.len() <= usize::from(u16::MAX),
                "工作表「{}」批注数量超出 XLS 对象编号范围",
                sheet.name
            );
            for (key, note) in sheet.notes.iter() {
                validate_note(sheet, key, note)?;
            }
            // The caller limits a BIFF8 workbook to 255 sheets.
            id += 1;
            let shapes = sheet.notes.len() as u32 + 1;
            sheets.push(Some(Drawing {
                id,
                first_shape: next_cluster * CLUSTER_SIZE,
                shapes,
            }));
            next_cluster += shapes.div_ceil(CLUSTER_SIZE);
        }
        Ok(Self { sheets })
    }

    pub(super) fn write_globals(&self, out: &mut Vec<u8>) {
        let drawings = || self.sheets.iter().flatten();
        let Some(last) = drawings().next_back() else {
            return;
        };
        let clusters = drawings()
            .map(|d| d.shapes.div_ceil(CLUSTER_SIZE))
            .sum::<u32>();
        let mut art = Vec::new();
        start_art(&mut art, 0x000f, 0xf000); // OfficeArtDggContainer
        start_art(&mut art, 0, 0xf006);
        push_u32(&mut art, last.first_shape + last.shapes);
        push_u32(&mut art, clusters + 1);
        push_u32(&mut art, drawings().map(|d| d.shapes).sum());
        push_u32(&mut art, drawings().count() as u32);
        for d in drawings() {
            for first in (0..d.shapes).step_by(CLUSTER_SIZE as usize) {
                push_u32(&mut art, u32::from(d.id));
                push_u32(&mut art, CLUSTER_SIZE.min(d.shapes - first));
            }
        }
        finish_group(&mut art);
        for (i, chunk) in art.chunks(MAX_BIFF_BODY).enumerate() {
            rec(out, if i == 0 { DRAWING_GROUP } else { CONTINUE }, chunk);
        }
    }

    pub(super) fn write_sheet(&self, out: &mut Vec<u8>, index: usize, sheet: &Sheet) -> Result<()> {
        let Some(drawing) = &self.sheets[index] else {
            return Ok(());
        };
        let mut notes: Vec<_> = sheet.notes.iter().collect();
        notes.sort_unstable_by_key(|(k, _)| (k.row, k.col));
        let (mut art, container, group) =
            drawing_header(drawing.id, drawing.first_shape, drawing.shapes);
        let mut ends = Vec::with_capacity(notes.len());
        for (i, &(key, _)) in notes.iter().enumerate() {
            note_shape(&mut art, key, drawing.first_shape + i as u32 + 1);
            ends.push(art.len());
        }
        finish_art(&mut art, group);
        finish_art(&mut art, container);

        let mut start = 0;
        for (i, (&(_, note), end)) in notes.iter().zip(ends).enumerate() {
            let textbox = end - 8; // the empty OfficeArtClientTextbox record
            rec(out, DRAWING, &art[start..textbox]);
            write_obj(out, i as u16 + 1)?;
            rec(out, DRAWING, &art[textbox..end]);
            write_txo(out, &note.text);
            start = end;
        }
        for (i, &(key, note)) in notes.iter().enumerate() {
            let flags = note_flags(sheet, key);
            write_note(out, note, i as u16 + 1, flags);
        }
        Ok(())
    }
}

pub(crate) fn note_flags(sheet: &Sheet, key: &CellRef) -> u16 {
    let hidden_row =
        sheet.hidden_rows.contains(&key.row) || sheet.hidden_rows_user.contains(&key.row);
    u16::from(hidden_row) << 7 | u16::from(sheet.hidden_cols.contains(&key.col)) << 8
}

pub(crate) fn validate_note(sheet: &Sheet, key: &CellRef, note: &Note) -> Result<()> {
    ensure!(
        key.row == note.r && key.col == note.c,
        "工作表「{}」批注坐标不一致",
        sheet.name
    );
    ensure!(
        key.row <= u32::from(u16::MAX) && key.col <= u32::from(u8::MAX),
        "工作表「{}」批注超出 XLS 范围",
        sheet.name
    );
    // MS-XLS NoteSh requires 1..54 UTF-16 code units in stAuthor.
    ensure!(
        (1..=54).contains(&note.author.encode_utf16().count()),
        "{}!{} 的 XLS 批注作者须为 1 至 54 个 UTF-16 码元",
        sheet.name,
        crate::model::cell_name(key.row, key.col)
    );
    ensure!(
        note.text.encode_utf16().count() <= 32_767,
        "{}!{} 的 XLS 批注正文超过 32767 个 UTF-16 码元",
        sheet.name,
        crate::model::cell_name(key.row, key.col)
    );
    Ok(())
}

// FDGG ends here. The two fixed record headers start at 0 and 8.
pub(crate) fn finish_group(art: &mut Vec<u8>) {
    finish_art(art, 16);
    // Workbook defaults for text fit, fill and line colors.
    properties(
        art,
        &[
            (0x00bf, 0x0008_0008),
            (0x0181, 0x0800_0041),
            (0x01c0, 0x0800_0040),
        ],
    );
    let colors = start_art(art, 0x0040, 0xf11e);
    for rgb in [0x0800_000d, 0x0800_000c, 0x0800_0017, 0x1000_00f7] {
        push_u32(art, rgb);
    }
    finish_art(art, colors);
    finish_art(art, 8);
}

pub(crate) fn drawing_header(id: u16, first_shape: u32, shapes: u32) -> (Vec<u8>, usize, usize) {
    let mut art = Vec::new();
    let container = start_art(&mut art, 0x000f, 0xf002);
    let dg = start_art(&mut art, id << 4, 0xf008);
    push_u32(&mut art, shapes);
    push_u32(&mut art, first_shape + shapes - 1);
    finish_art(&mut art, dg);
    let group = start_art(&mut art, 0x000f, 0xf003);
    let patriarch = start_art(&mut art, 0x000f, 0xf004);
    let coords = start_art(&mut art, 0x0001, 0xf009);
    art.extend_from_slice(&[0; 16]); // OfficeArtFSPGR bounding box
    finish_art(&mut art, coords);
    shape(&mut art, 0, first_shape, 0x0005); // group | patriarch
    finish_art(&mut art, patriarch);
    (art, container, group)
}

fn start_art(out: &mut Vec<u8>, options: u16, kind: u16) -> usize {
    push_u16(out, options);
    push_u16(out, kind);
    push_u32(out, 0);
    out.len()
}

pub(crate) fn finish_art(out: &mut [u8], body: usize) {
    let len = (out.len() - body) as u32;
    out[body - 4..body].copy_from_slice(&len.to_le_bytes());
}

fn shape(out: &mut Vec<u8>, shape_type: u16, id: u32, flags: u32) {
    let body = start_art(out, (shape_type << 4) | 2, 0xf00a);
    push_u32(out, id);
    push_u32(out, flags);
    finish_art(out, body);
}

fn properties(out: &mut Vec<u8>, items: &[(u16, u32)]) {
    let body = start_art(out, ((items.len() as u16) << 4) | 3, 0xf00b);
    for &(property, value) in items {
        push_u16(out, property);
        push_u32(out, value);
    }
    finish_art(out, body);
}

pub(crate) fn note_shape(out: &mut Vec<u8>, key: &CellRef, id: u32) {
    let container = start_art(out, 0x000f, 0xf004);
    shape(out, 202, id, 0x0a00); // msosptTextBox, hasAnchor | hasShapeType
    properties(
        out,
        &[
            (0x0080, id),          // lTxid: nonzero and unique within the drawing
            (0x008b, 2),           // wrapText
            (0x00bf, 0x0008_0008), // fit text to shape
            (0x0181, 0x0800_0050), // system tooltip background
            (0x0183, 0x0800_0050),
            (0x01bf, 0x0010_0010), // filled
            (0x01c0, 0x0800_0051), // system tooltip foreground
            (0x03bf, 0x0002_0002), // hidden until the cell note is shown
        ],
    );
    let anchor = start_art(out, 0, 0xf010);
    // Keep a nonempty box entirely inside the grid, including notes on IV65536.
    let col = (key.col + 1).min(253) as u16;
    let row = key.row.saturating_sub(1).min(65_531) as u16;
    for word in [3, col, 32, row, 32, col + 2, 256, row + 4, 128] {
        push_u16(out, word);
    }
    finish_art(out, anchor);
    start_art(out, 0, 0xf011); // OfficeArtClientData / Obj
    start_art(out, 0, 0xf00d); // OfficeArtClientTextbox / TxO
    finish_art(out, container);
}

pub(crate) fn write_obj(out: &mut Vec<u8>, object_id: u16) -> Result<()> {
    let start = begin_rec(out, 0x005d);
    for word in [0x0015, 18, 0x0019, object_id, 0x4011] {
        // FtCmo
        push_u16(out, word);
    }
    out.extend_from_slice(&[0; 12]);
    push_u16(out, 0x000d); // FtNts
    push_u16(out, 22);
    let mut guid = [0u8; 16];
    getrandom::fill(&mut guid).map_err(|e| anyhow::anyhow!("生成 XLS 批注标识失败：{e}"))?;
    guid[7] = (guid[7] & 0x0f) | 0x40; // GUID Data3 is little-endian
    guid[8] = (guid[8] & 0x3f) | 0x80;
    out.extend_from_slice(&guid);
    out.extend_from_slice(&[0; 6]); // not shared + unused
    out.extend_from_slice(&[0; 4]); // FtEnd
    end_rec(out, start);
    Ok(())
}

pub(crate) fn write_txo(out: &mut Vec<u8>, text: &str) {
    let units = text.encode_utf16().count() as u16;
    let mut txo = [0u8; 18];
    txo[..2].copy_from_slice(&0x0212u16.to_le_bytes()); // left/top, text locked
    txo[10..12].copy_from_slice(&units.to_le_bytes());
    if units != 0 {
        txo[12..14].copy_from_slice(&16u16.to_le_bytes());
    }
    rec(out, 0x01b6, &txo);
    if units != 0 {
        let wide = !text.is_ascii();
        let encoded;
        let bytes = if wide {
            encoded = text
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>();
            encoded.as_slice()
        } else {
            text.as_bytes()
        };
        let mut start = begin_rec(out, CONTINUE);
        out.push(u8::from(wide));
        write_continued_chars(out, &mut start, bytes, wide);
        end_rec(out, start);
        let mut runs = [0; 16]; // one run using FONT 0 and the terminating TxOLastRun
        runs[8..10].copy_from_slice(&units.to_le_bytes());
        rec(out, CONTINUE, &runs);
    }
}

pub(crate) fn write_note(out: &mut Vec<u8>, note: &Note, object_id: u16, flags: u16) {
    let start = begin_rec(out, 0x001c);
    for word in [note.r as u16, note.c as u16, flags, object_id] {
        push_u16(out, word);
    }
    push_unicode_str(out, &note.author);
    out.push(0); // NoteSh.unused2
    end_rec(out, start);
}
