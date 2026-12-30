//! Saving an edited `.xls` into another folder keeps its external links on the same files.
//!
//! The original package is patched, so its `SUPBOOK` paths would otherwise be read relative to
//! the new folder and could silently reach a different workbook with the same name.
use super::*;
use crate::xlinks::ExternalBook;
use crate::xls_formula::{BookSheets, DecodedSupBook, decode_virtual_path, encode_virtual_path};

const SUPBOOK: u16 = 0x01AE;
/// MS-XLS 2.4.271 allows 1..=255 characters.
const MAX_PATH_UNITS: usize = 255;
const CANNOT_MOVE: &str = "无法在目标文件夹保留此工作簿的外部链接，未生成文件。请保存到原文件夹；不含宏的工作簿也可另存为 .xlsx";

/// One entry for every link of the workbook, in `SUPBOOK` order.
#[derive(Clone, Debug)]
pub(in crate::xlsx) struct LinkMove {
    from: String,
    to: String,
    /// The new `VirtualPath`, when this link moves.
    path: Option<String>,
}

/// The paths needed in the folder of `new`, or nothing when every link stays valid as it is.
/// Fails before anything is written when a path has no BIFF8 form.
pub(in crate::xlsx) fn link_moves(wb: &Workbook, old: &Path, new: &Path) -> Result<Vec<LinkMove>> {
    let (Some(home), Some(folder)) =
        (crate::xlinks::abs_parent_dir(old), crate::xlinks::abs_parent_dir(new))
    else {
        return Ok(Vec::new());
    };
    if crate::path_norm::eq_nfc_case_insensitive(&home.to_string_lossy(), &folder.to_string_lossy()) {
        return Ok(Vec::new());
    }
    let moves = wb
        .links
        .iter()
        .map(|link| {
            let mut moved = [ExternalBook {
                target: link.target.clone(),
                abs: link.abs.clone(),
                ..Default::default()
            }];
            // A DDE or OLE source has no worksheets, and its "path" is not a file.
            let stays = LinkMove { from: link.target.clone(), to: link.target.clone(), path: None };
            // A source of the same drive keeps its path, unless it is now below the new folder.
            let rooted = crate::xlinks::is_drive_rooted_link_target(&link.target);
            if link.sheets.is_empty()
                || !rooted && !crate::xlinks::needs_rebase_for_paths(&moved, old, new)
            {
                return Ok(stays);
            }
            crate::xlinks::rebase_links_between_paths(&mut moved, old, new);
            let path = crate::xlinks::target_to_path(&moved[0].target, Some(&folder))
                .and_then(|p| encode_virtual_path(&p, &folder))
                .filter(|p| p.encode_utf16().count() <= MAX_PATH_UNITS)
                .context(CANNOT_MOVE)?;
            let to = decode_virtual_path(&path);
            Ok(if to == stays.from { stays } else { LinkMove { to, path: Some(path), ..stays } })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(if moves.iter().any(|m| m.path.is_some()) { moves } else { Vec::new() })
}

/// Give the live workbook the paths its new file now contains. A link the user changed while the
/// save was running keeps that change.
pub(in crate::xlsx) fn adopt_link_moves(links: &mut [ExternalBook], moves: &[LinkMove]) {
    if links.len() == moves.len() {
        for (link, moved) in links.iter_mut().zip(moves).filter(|(l, m)| l.target == m.from) {
            link.target.clone_from(&moved.to);
        }
    }
}

/// `(record span including CONTINUE, source, worksheets)` for every link the reader reports.
fn sources(data: &[u8]) -> Result<Vec<(Range<usize>, String, Vec<String>)>> {
    let (mut at, mut scratch, mut found) = (0usize, Vec::new(), Vec::new());
    loop {
        let (id, len) = (word(data, at)?, usize::from(word(data, at + 2)?));
        ensure!(at + 4 + len <= data.len(), "工作簿全局记录截断");
        if id == 0x000A {
            return Ok(found);
        }
        if id != SUPBOOK {
            at += 4 + len;
            continue;
        }
        let (book, end) =
            crate::xls_read::parse_supbook_with_continuations(data, at + 4, len, &mut scratch);
        if let DecodedSupBook::External { file, sheets } = book
            && !file.is_empty()
            && file != " "
        {
            found.push((at..end, file, sheets));
        }
        at = end;
    }
}

/// Rewrite the moved `SUPBOOK` paths in the finished `file`, returning its new digest and length.
pub(in crate::xlsx) fn move_links(
    file: &Path,
    digest_before: [u8; 32],
    moves: &[LinkMove],
) -> Result<([u8; 32], u64)> {
    rewrite(file, digest_before, moves).context(CANNOT_MOVE)
}

fn rewrite(file: &Path, before: [u8; 32], moves: &[LinkMove]) -> Result<([u8; 32], u64)> {
    let (part, data, _) = workbook_stream(file)?;
    let layout = WorkbookLayout::parse(&data)?;
    layout.ensure_relocatable()?;
    check_relocatable_cfb_source(file, None, &data, &layout)?;
    let books = sources(&data)?;
    ensure!(
        books.len() == moves.len() && books.iter().zip(moves).all(|(b, m)| b.1 == m.from),
        "外部链接与文件记录不一致"
    );
    let mut patched_supbooks = Vec::new();
    for ((span, _, sheets), moved) in books.into_iter().zip(moves) {
        if let Some(path) = &moved.path {
            let mut record = Vec::new();
            crate::xls_write::emit_external_supbook(
                &mut record,
                &BookSheets { file: path.clone(), sheets },
            )?;
            patched_supbooks.push((span, record));
        }
    }
    let sst = SstAppender::from_stream(&data, &layout)?;
    let moved = layout.relocate_with_globals(
        &data,
        &sst,
        &GlobalsAppend { patched_supbooks, ..Default::default() },
        &vec![SheetRewrite::Unchanged; layout.substreams.len()],
        RelocOptions::default(),
    )?;
    ensure!(
        sources(&moved.bytes)?.iter().map(|b| &b.1).eq(moves.iter().map(|m| &m.to)),
        "外部链接路径写入后不一致"
    );
    commit_cfb_workbook_stream(file, part, &moved.bytes, None, &mut None, &mut true)?;
    let done = (digest(file)?, std::fs::metadata(file)?.len());
    // Later saves compare the live links with this file, so its baseline has to follow.
    if let Some((mut base, diag, complete)) = lookup_baseline(before) {
        adopt_link_moves(&mut base.links, moves);
        cache_baseline(done.0, &base, &diag, complete);
    }
    Ok(done)
}
