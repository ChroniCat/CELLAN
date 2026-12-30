//! Web archives (MHTML, `.mht`) saved as `.xls`: a mail message whose parts are the pages.
//!
//! Excel writes one frame page that lists the worksheets, a page for each of them and a shared
//! style sheet. Other programs send a single page.

use super::{decode_html_entities, decode_text_bytes_as, find_ascii_ci, html_attr_value, find_html_tag_close};
use base64::Engine;

pub(super) struct Page {
    pub(super) html: String,
    pub(super) name: Option<String>,
}

pub(super) struct Archive {
    pub(super) pages: Vec<Page>,
    pub(super) encoding_name: String,
    /// Characters that could not be decoded.
    pub(super) damaged: usize,
}

struct Part {
    kind: String,
    charset: Option<&'static encoding_rs::Encoding>,
    location: String,
    body: Vec<u8>,
}

/// Decoded pages and the listed worksheets that cannot be matched to a page.
pub(super) fn read(bytes: &[u8]) -> Option<(Archive, Vec<String>)> {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let head = head.trim_start_matches(['\u{feff}', '\u{fffd}']).trim_start();
    let mime = ["mime-version:", "content-type: multipart/", "from:", "subject:", "date:"];
    if !mime.iter().any(|name| head.get(..name.len()).is_some_and(|h| h.eq_ignore_ascii_case(name)))
        || find_ascii_ci(head, b"content-type:").is_none()
    {
        return None;
    }
    let start = bytes.iter().position(|b| b.is_ascii_alphabetic())?;
    let mut parts = Vec::new();
    collect(&bytes[start..], 0, &mut parts);

    let mut encoding_name = None;
    let mut damaged = 0;
    let mut texts = Vec::new();
    for part in parts {
        if let Some(text) = decode_text_bytes_as(&part.body, part.charset) {
            if part.kind == "text/html" {
                encoding_name.get_or_insert(text.encoding_name);
                damaged += text.damaged;
            }
            texts.push((part.kind, part.location, text.text));
        }
    }
    let css: String =
        texts.iter().filter(|(kind, ..)| kind == "text/css").map(|(.., text)| text.as_str()).collect();
    let page = |html: &str, name: Option<String>| Page {
        html: if css.is_empty() { html.to_owned() } else { format!("<style>{css}</style>{html}") },
        name,
    };
    let html = |(kind, ..): &&(String, String, String)| kind == "text/html";
    // The frame page of a workbook names its worksheets in order.
    let locations: Vec<Vec<String>> =
        texts.iter().filter(html).map(|(_, location, _)| address(&[], location)).collect();
    let mut listed = Vec::new();
    for ((_, _, frame), location) in texts.iter().filter(html).zip(&locations) {
        let folder = &location[..location.len().saturating_sub(1)];
        listed.extend(listed_sheets(frame).into_iter().map(|(name, target)| (name, address(folder, &target))));
    }
    let found = pages_of(&listed.iter().map(|(_, target)| target.as_slice()).collect::<Vec<_>>(), &locations);
    let bodies: Vec<&str> = texts.iter().filter(html).map(|(.., text)| text.as_str()).collect();
    let missing: Vec<String> =
        listed.iter().zip(&found).filter(|(_, at)| at.is_none()).map(|((name, _), _)| name.clone()).collect();
    let pages = if missing.len() == listed.len() {
        bodies.iter().map(|text| page(text, None)).collect()
    } else {
        listed.into_iter().zip(found).map(|((name, _), at)| page(at.map_or("", |i| bodies[i]), Some(name))).collect()
    };
    Some((Archive { pages, encoding_name: encoding_name?, damaged }, missing))
}

/// The folders and the file name of `link`, seen from `folder`, in lower case as Windows compares
/// them. The scheme of a local file is left out, because programs write it in several ways.
fn address(folder: &[String], link: &str) -> Vec<String> {
    let link = link.trim().replace('\\', "/");
    let link = crate::fixups::percent_decode_uri(link.split(['#', '?']).next().unwrap_or(""));
    let (rooted, path) = match link.split_once("://") {
        Some((_, rest)) => (true, rest),
        None => (link.starts_with('/') || link.get(1..3) == Some(":/"), link.as_str()),
    };
    let mut out = if rooted { Vec::new() } else { folder.to_vec() };
    for step in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if step == ".." {
            out.pop();
        } else {
            out.push(step.to_lowercase());
        }
    }
    out
}

/// The page each worksheet points to. Files that were moved or copied keep old addresses, so the
/// end of the address decides when the whole does not fit, unless two pages fit equally well.
fn pages_of(wanted: &[&[String]], locations: &[Vec<String>]) -> Vec<Option<usize>> {
    let mut found: Vec<Option<usize>> = wanted
        .iter()
        .map(|&target| {
            let mut same = (0..locations.len()).filter(|&i| !target.is_empty() && locations[i] == target);
            same.next().filter(|_| same.next().is_none())
        })
        .collect();
    let exact = found.clone();
    for (target, slot) in wanted.iter().zip(&mut found).filter(|(_, slot)| slot.is_none()) {
        let fits = |i: usize| {
            let common = locations[i].iter().rev().zip(target.iter().rev()).take_while(|(a, b)| a == b).count();
            (common, common == locations[i].len())
        };
        let free = || (0..locations.len()).filter(|&i| !exact.contains(&Some(i)) && fits(i).0 > 0);
        if let Some(best) = free().map(fits).max() {
            let mut ends = free().filter(|&i| fits(i) == best);
            *slot = ends.next().filter(|_| ends.next().is_none());
        }
    }
    // A page can only be guessed for one worksheet.
    let guesses = found.clone();
    for (i, slot) in found.iter_mut().enumerate() {
        if exact[i].is_none() && slot.is_some() && guesses.iter().enumerate().any(|(j, g)| j != i && g == slot) {
            *slot = None;
        }
    }
    found
}

/// `<x:Name>` and `<x:WorksheetSource HRef="...">` of every `<x:ExcelWorksheet>`.
fn listed_sheets(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(start) = find_ascii_ci(&html[at..], b"<x:excelworksheet>").map(|r| at + r) {
        let end = find_ascii_ci(&html[start..], b"</x:excelworksheet>").map_or(html.len(), |r| start + r);
        let entry = &html[start..end];
        let name = find_ascii_ci(entry, b"<x:name>").and_then(|from| {
            let from = from + 8;
            let to = from + find_ascii_ci(&entry[from..], b"</x:name>")?;
            // Excel writes a space inside the name as a no-break space.
            Some(decode_html_entities(&entry[from..to]).replace('\u{a0}', " ").trim().to_owned())
        });
        let target = find_ascii_ci(entry, b"<x:worksheetsource").and_then(|from| {
            let to = from + find_html_tag_close(&entry[from..])?;
            html_attr_value(&entry[from..=to], b"href")
        });
        if let (Some(name), Some(target)) = (name, target) {
            out.push((name, target));
        }
        at = end.max(start + 1);
    }
    out
}

fn collect(bytes: &[u8], depth: usize, out: &mut Vec<Part>) {
    let (headers, body) = split_headers(bytes);
    let header = |name: &str| {
        headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map_or("", |(_, value)| value.as_str())
    };
    let content = header("content-type");
    let kind = content.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if kind.starts_with("multipart/") {
        if depth < 4
            && let Some(boundary) = parameter(content, "boundary")
        {
            for part in split_parts(body, &boundary) {
                collect(part, depth + 1, out);
            }
        }
        return;
    }
    if !matches!(kind.as_str(), "text/html" | "text/css") {
        return;
    }
    let body = match header("content-transfer-encoding").trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let clean: Vec<u8> = body
                .iter()
                .copied()
                .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
                .collect();
            base64::engine::general_purpose::STANDARD_NO_PAD.decode(clean).unwrap_or_default()
        }
        "quoted-printable" => quoted_printable(body),
        _ => body.to_vec(),
    };
    let charset =
        parameter(content, "charset").and_then(|name| encoding_rs::Encoding::for_label(name.as_bytes()));
    out.push(Part { kind, charset, location: header("content-location").trim().to_owned(), body });
}

/// The header fields, with folded lines joined, and the rest.
fn split_headers(bytes: &[u8]) -> (Vec<(String, String)>, &[u8]) {
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let end = bytes[at..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |r| at + r + 1);
        let raw = String::from_utf8_lossy(&bytes[at..end]);
        let line = raw.trim_end_matches(['\r', '\n']);
        at = end;
        if line.trim().is_empty() {
            break;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = fields.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((key, value)) = line.split_once(':') {
            fields.push((key.trim().to_owned(), value.trim().to_owned()));
        }
    }
    (fields, &bytes[at..])
}

/// `name="value"` or `name=value` after the first `;`.
fn parameter(content: &str, name: &str) -> Option<String> {
    content.split(';').skip(1).find_map(|item| {
        let (key, value) = item.split_once('=')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().trim_matches('"').to_owned())
    })
}

fn split_parts<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let mark = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut start = None;
    let mut at = 0;
    while at < body.len() {
        let end = body[at..].iter().position(|&b| b == b'\n').map_or(body.len(), |r| at + r + 1);
        if let Some(rest) = body[at..end].strip_prefix(mark.as_slice()) {
            let rest = rest.trim_ascii();
            if rest.is_empty() || rest == b"--" {
                if let Some(from) = start.take() {
                    parts.push(&body[from..at]);
                }
                if !rest.is_empty() {
                    return parts;
                }
                start = Some(end);
            }
        }
        at = end;
    }
    // A cut-off file has no closing line.
    parts.extend(start.map(|from| &body[from..]));
    parts
}

fn quoted_printable(body: &[u8]) -> Vec<u8> {
    let hex = |b: u8| char::from(b).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(body.len());
    let mut at = 0;
    while at < body.len() {
        if body[at] != b'=' {
            out.push(body[at]);
            at += 1;
            continue;
        }
        if let (Some(high), Some(low)) = (
            body.get(at + 1).copied().and_then(hex),
            body.get(at + 2).copied().and_then(hex),
        ) {
            out.push(high << 4 | low);
            at += 3;
            continue;
        }
        // `=` at the end of a line joins it with the next one.
        let mut next = at + 1;
        while matches!(body.get(next), Some(b' ' | b'\t' | b'\r')) {
            next += 1;
        }
        if body.get(next) == Some(&b'\n') {
            at = next + 1;
        } else {
            out.push(b'=');
            at += 1;
        }
    }
    out
}
