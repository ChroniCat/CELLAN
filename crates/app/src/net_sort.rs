//! The receiver expands a sort against its own immutable source. Only the exact
//! operations (including ownership timestamps, cached results and styles) whose
//! digest matches the sender are accepted. A miss requests ordinary cell frames.
use sha2::{Digest, Sha256};
use sheetcore::style::CellStyle;
use sheetcore::sync::{Msg, Op, SortPermutation, ValueWire};
use sheetcore::wire::{PreparedPayload, WireCompression};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SortTarget {
    pub document: u64,
    pub sheet: usize,
    pub identity: u64,
    pub coordinates: u64,
    pub coord_epoch: u64,
}

impl SortTarget {
    pub fn capture(document: u64, workbook: &sheetcore::Workbook, sheet: usize) -> Option<Self> {
        let gate = crate::bg_gate::CoordGate::sheet(document, workbook, sheet)?;
        Some(Self {
            document: gate.doc_uid,
            sheet,
            identity: gate.sheet_identity?,
            coordinates: gate.sheet_coord_rev?,
            coord_epoch: gate.coord_epoch,
        })
    }

    pub fn gate(&self) -> crate::bg_gate::CoordGate {
        crate::bg_gate::CoordGate {
            doc_uid: self.document,
            coord_epoch: self.coord_epoch,
            sheet_idx: Some(self.sheet),
            sheet_identity: Some(self.identity),
            sheet_coord_rev: Some(self.coordinates),
        }
    }

    pub fn valid(&self, document: u64, workbook: &sheetcore::Workbook) -> bool {
        self.gate().matches_sheet(document, workbook) == Some(self.sheet)
    }
}

type StyleItem = (u32, u32, CellStyle);

/// Compact palette-deduplicated style list for [`SortBatch`].
///
/// Stores each unique [`CellStyle`] once behind `Arc<CellStyle>` and compact
/// `(row, col, palette_idx)` entries per styled cell, eliminating hundreds of thousands
/// of full `CellStyle` clones on Host UI, background sort expansion, `RoomGrids::apply`,
/// SHA-256 digesting, and Guest `apply_remote_sort`.
///
/// Legacy wire fallback / repair / confirmation call sites that require `&[(u32, u32, CellStyle)]`
/// materialize the flat slice lazily on demand via `OnceLock`.
#[derive(Debug, Default)]
pub(crate) struct SortStyles {
    palette: Vec<Arc<CellStyle>>,
    palette_index: std::collections::HashMap<u64, Vec<u32>>,
    entries: Vec<(u32, u32, u32)>,
    materialized: std::sync::OnceLock<Vec<StyleItem>>,
}

impl SortStyles {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn palette(&self) -> &[Arc<CellStyle>] {
        &self.palette
    }

    #[inline]
    pub fn entries(&self) -> &[(u32, u32, u32)] {
        &self.entries
    }

    pub fn intern_style(&mut self, style: CellStyle) -> u32 {
        let h = sheetcore::sync::cell_style_hash(&style);
        if let Some(bucket) = self.palette_index.get(&h) {
            for &idx in bucket {
                if *self.palette[idx as usize] == style {
                    return idx;
                }
            }
        }
        let idx = self.palette.len() as u32;
        self.palette.push(Arc::new(style));
        self.palette_index.entry(h).or_default().push(idx);
        idx
    }

    pub fn intern_arc(&mut self, style: &Arc<CellStyle>) -> u32 {
        let h = sheetcore::sync::cell_style_hash(style);
        if let Some(bucket) = self.palette_index.get(&h) {
            for &idx in bucket {
                if Arc::ptr_eq(&self.palette[idx as usize], style)
                    || *self.palette[idx as usize] == **style
                {
                    return idx;
                }
            }
        }
        let idx = self.palette.len() as u32;
        self.palette.push(style.clone());
        self.palette_index.entry(h).or_default().push(idx);
        idx
    }

    #[inline]
    pub fn push_indexed(&mut self, row: u32, col: u32, palette_idx: u32) {
        debug_assert!((palette_idx as usize) < self.palette.len());
        self.materialized.take();
        self.entries.push((row, col, palette_idx));
    }

    pub fn push(&mut self, (row, col, style): StyleItem) {
        let idx = self.intern_style(style);
        self.push_indexed(row, col, idx);
    }

    fn as_materialized_slice(&self) -> &[StyleItem] {
        self.materialized.get_or_init(|| {
            self.entries
                .iter()
                .map(|&(r, c, idx)| (r, c, (*self.palette[idx as usize]).clone()))
                .collect()
        })
    }

    pub fn iter(&self) -> std::slice::Iter<'_, StyleItem> {
        self.as_materialized_slice().iter()
    }

    pub fn chunks(&self, chunk_size: usize) -> std::slice::Chunks<'_, StyleItem> {
        self.as_materialized_slice().chunks(chunk_size)
    }

    #[cfg(test)]
    pub(crate) fn is_materialized(&self) -> bool {
        self.materialized.get().is_some()
    }
}

impl From<Vec<StyleItem>> for SortStyles {
    fn from(items: Vec<StyleItem>) -> Self {
        let mut out = Self {
            entries: Vec::with_capacity(items.len()),
            ..Self::default()
        };
        for item in items {
            out.push(item);
        }
        out
    }
}

impl PartialEq for SortStyles {
    fn eq(&self, other: &Self) -> bool {
        self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .zip(other.entries.iter())
                .all(|(&(r1, c1, i1), &(r2, c2, i2))| {
                    r1 == r2
                        && c1 == c2
                        && (Arc::ptr_eq(&self.palette[i1 as usize], &other.palette[i2 as usize])
                            || *self.palette[i1 as usize] == *other.palette[i2 as usize])
                })
    }
}

impl<'a> IntoIterator for &'a SortStyles {
    type Item = &'a (u32, u32, u32);
    type IntoIter = std::slice::Iter<'a, (u32, u32, u32)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

const SORT_FALLBACK_MAX_PLAIN_LINE: usize = 64 * 1024 * 1024 / 4 * 3 - 64;
const SORT_FALLBACK_MAX_COMPACT_PALETTE_JSON: usize = 8 * 1024 * 1024;
const SORT_FALLBACK_OP_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SortFallbackProfile {
    CompactV8Lz4,
    CompactV7Deflate,
    JsonPaletteDeflate,
    JsonPlainDeflate,
}

impl SortFallbackProfile {
    #[inline]
    pub(crate) const fn from_peer_caps(
        compact_v3: bool,
        use_lz4: bool,
        palette_styles: bool,
    ) -> Self {
        if compact_v3 {
            if use_lz4 {
                Self::CompactV8Lz4
            } else {
                Self::CompactV7Deflate
            }
        } else if palette_styles {
            Self::JsonPaletteDeflate
        } else {
            Self::JsonPlainDeflate
        }
    }
}

#[derive(Debug, Default)]
struct SortWireCache {
    offer_json: std::sync::OnceLock<Arc<str>>,
    offer_lz4: std::sync::OnceLock<Arc<PreparedPayload>>,
    offer_deflate: std::sync::OnceLock<Arc<PreparedPayload>>,
    fallback_compact_v8_lz4: std::sync::OnceLock<Arc<[Arc<PreparedPayload>]>>,
    fallback_compact_v7_deflate: std::sync::OnceLock<Arc<[Arc<PreparedPayload>]>>,
    fallback_json_palette_deflate: std::sync::OnceLock<Arc<[Arc<PreparedPayload>]>>,
    fallback_json_plain_deflate: std::sync::OnceLock<Arc<[Arc<PreparedPayload>]>>,
}

#[derive(Debug)]
pub(crate) struct SortBatch {
    pub plan: SortPermutation,
    pub ops: Vec<Arc<Op>>,
    pub styles: SortStyles,
    checksum: std::sync::OnceLock<[u8; 32]>,
    estimated_wire_bytes: std::sync::OnceLock<usize>,
    wire_cache: SortWireCache,
}

impl SortBatch {
    pub fn new(plan: SortPermutation, ops: Vec<Arc<Op>>, styles: impl Into<SortStyles>) -> Self {
        Self {
            plan,
            ops,
            styles: styles.into(),
            checksum: Default::default(),
            estimated_wire_bytes: Default::default(),
            wire_cache: Default::default(),
        }
    }

    /// Cached estimate of the actual encoded/wire + retained payload bytes of this sort batch
    /// without materializing `self.styles` (F31).
    pub(crate) fn estimated_wire_bytes(&self) -> usize {
        *self.estimated_wire_bytes.get_or_init(|| {
            let plan_bytes = self.plan.order.len().saturating_mul(8).saturating_add(256);
            let ops_bytes: usize = self
                .ops
                .iter()
                .map(|o| {
                    o.value
                        .text_payload_len()
                        .saturating_add(o.formula.as_deref().map_or(0, str::len))
                        .saturating_add(96)
                })
                .sum();
            let styles_bytes = self
                .styles
                .palette()
                .len()
                .saturating_mul(128)
                .saturating_add(self.styles.entries().len().saturating_mul(16));
            plan_bytes
                .saturating_add(ops_bytes)
                .saturating_add(styles_bytes)
                .max(256)
        })
    }

    pub fn offer(&self) -> SortPermutation {
        let mut plan = self.plan.clone();
        plan.digest = *self
            .checksum
            .get_or_init(|| digest(&self.ops, &self.styles));
        plan
    }

    fn offer_json(&self) -> &str {
        self.wire_cache
            .offer_json
            .get_or_init(|| {
                Arc::<str>::from(
                    serde_json::to_string(&Msg::SortPermutation(self.offer()))
                        .expect("serializable SortPermutation"),
                )
            })
            .as_ref()
    }

    /// Lazily serialize & compress the `Msg::SortPermutation` offer once per codec
    /// (`WireCompression::Lz4` vs `WireCompression::Deflate`) and share across all peers.
    pub(crate) fn prepared_offer(&self, use_lz4: bool) -> Arc<PreparedPayload> {
        let (slot, codec) = if use_lz4 {
            (&self.wire_cache.offer_lz4, WireCompression::Lz4)
        } else {
            (&self.wire_cache.offer_deflate, WireCompression::Deflate)
        };
        Arc::clone(slot.get_or_init(|| {
            sheetcore::wire::prepare_payload_with_codec(self.offer_json(), codec)
        }))
    }

    /// Lazily build & compress host -> guest fallback cell + style frames once per peer profile.
    ///
    /// Compact and palette profiles encode styles directly from `self.styles.palette()` +
    /// `self.styles.entries()` into `Msg::StylePaletteOp` without materializing per-cell clones.
    pub(crate) fn prepared_fallback_frames(
        &self,
        profile: SortFallbackProfile,
    ) -> Arc<[Arc<PreparedPayload>]> {
        let slot = match profile {
            SortFallbackProfile::CompactV8Lz4 => &self.wire_cache.fallback_compact_v8_lz4,
            SortFallbackProfile::CompactV7Deflate => &self.wire_cache.fallback_compact_v7_deflate,
            SortFallbackProfile::JsonPaletteDeflate => {
                &self.wire_cache.fallback_json_palette_deflate
            }
            SortFallbackProfile::JsonPlainDeflate => &self.wire_cache.fallback_json_plain_deflate,
        };
        Arc::clone(slot.get_or_init(|| self.build_fallback_frames(profile)))
    }

    fn build_fallback_frames(&self, profile: SortFallbackProfile) -> Arc<[Arc<PreparedPayload>]> {
        let mut out: Vec<Arc<PreparedPayload>> = Vec::new();
        if !self.ops.is_empty() {
            let mut start = 0usize;
            let mut bytes = 0usize;
            for (idx, op) in self.ops.iter().enumerate() {
                let text_len = op.value.text_payload_len();
                let size = text_len + op.formula.as_deref().map_or(0, str::len) + 96;
                if idx > start
                    && (idx - start >= sheetcore::sync::LIVE_OP_BATCH
                        || bytes + size > SORT_FALLBACK_OP_BYTES)
                {
                    push_sort_fallback_ops_slice(&self.ops[start..idx], profile, &mut out);
                    start = idx;
                    bytes = 0;
                }
                bytes += size;
            }
            if start < self.ops.len() {
                push_sort_fallback_ops_slice(&self.ops[start..], profile, &mut out);
            }
        }

        if !self.styles.is_empty() {
            let palette_arcs = self.styles.palette();
            let entries = self.styles.entries();
            match profile {
                SortFallbackProfile::CompactV8Lz4
                | SortFallbackProfile::CompactV7Deflate
                | SortFallbackProfile::JsonPaletteDeflate => {
                    let mut pidx_to_local = vec![u16::MAX; palette_arcs.len()];
                    let mut used_pidxs = Vec::new();
                    for chunk in entries.chunks(sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS) {
                        push_sort_fallback_palette_styles_chunk(
                            self.plan.site,
                            self.plan.sheet,
                            palette_arcs,
                            chunk,
                            &mut pidx_to_local,
                            &mut used_pidxs,
                            profile,
                            &mut out,
                        );
                    }
                }
                SortFallbackProfile::JsonPlainDeflate => {
                    push_sort_fallback_plain_styles(
                        self.plan.site,
                        self.plan.sheet,
                        palette_arcs,
                        entries,
                        &mut out,
                    );
                }
            }
        }
        Arc::from(out)
    }

    pub fn expand(
        plan: &SortPermutation,
        read: impl FnMut(u32, u32) -> (ValueWire, Option<Arc<str>>, Arc<CellStyle>),
    ) -> Option<Self> {
        Self::expand_while(plan, None, read, || true)
    }

    fn expand_while(
        plan: &SortPermutation,
        active_offsets: Option<&[u32]>,
        mut read: impl FnMut(u32, u32) -> (ValueWire, Option<Arc<str>>, Arc<CellStyle>),
        pending: impl Fn() -> bool,
    ) -> Option<Self> {
        if !plan.valid() {
            return None;
        }
        let (r1, c1, r2, c2) = plan.region;
        let (first, start, end) = if plan.horizontal {
            (c1, r1, r2)
        } else {
            (r1, c1, c2)
        };
        let coords = |line, offset| {
            if plan.horizontal {
                (offset, line)
            } else {
                (line, offset)
            }
        };
        let mut ops = Vec::new();
        let mut styles = SortStyles::new();
        let mut style_ptr_cache: std::collections::HashMap<usize, u32> =
            std::collections::HashMap::new();
        for (i, &src) in plan.order.iter().enumerate() {
            if i % 64 == 0 && !pending() {
                return None;
            }
            let dst = first + i as u32;
            if dst == src {
                continue;
            }
            let mut visit_offset = |step: usize, offset: u32| -> Option<()> {
                if step != 0 && step % 2048 == 0 && !pending() {
                    return None;
                }
                let (r, c) = coords(src, offset);
                let (row, col) = coords(dst, offset);
                let (value, formula, style) = read(r, c);
                let (before, prev_formula, prev_style) = read(row, col);
                let formula = formula.map(|f| {
                    let shift = i64::from(dst) - i64::from(src);
                    let translated = sheetcore::refs::translate(
                        &f,
                        if plan.horizontal { 0 } else { shift },
                        if plan.horizontal { shift } else { 0 },
                        &plan.name,
                    );
                    if translated == *f {
                        f
                    } else {
                        Arc::<str>::from(translated)
                    }
                });
                let same_style = Arc::ptr_eq(&style, &prev_style) || style == prev_style;
                if before == value && formula == prev_formula && same_style {
                    return Some(());
                }
                if !same_style {
                    let ptr = Arc::as_ptr(&style) as usize;
                    let pidx = if let Some(&cached) = style_ptr_cache.get(&ptr) {
                        cached
                    } else {
                        let idx = styles.intern_arc(&style);
                        // Cache only when `styles.palette[idx]` pins this exact `Arc` alive
                        // for the entire expansion, preventing any pointer-reuse ABA.
                        if Arc::ptr_eq(&styles.palette[idx as usize], &style) {
                            style_ptr_cache.insert(ptr, idx);
                        }
                        idx
                    };
                    styles.push_indexed(row, col, pidx);
                }
                let ts = plan.first_ts.checked_add(ops.len() as u64)?;
                if ts > sheetcore::sync::MAX_LOGICAL_TS {
                    return None;
                }
                ops.push(Arc::new(Op {
                    sheet: plan.sheet,
                    row,
                    col,
                    value,
                    formula,
                    ts,
                    site: plan.site,
                }));
                Some(())
            };
            if let Some(offsets) = active_offsets {
                for (step, &offset) in offsets.iter().enumerate() {
                    visit_offset(step, offset)?;
                }
            } else {
                for (step, offset) in (start..=end).enumerate() {
                    visit_offset(step, offset)?;
                }
            }
        }
        (digest(&ops, &styles) == plan.digest).then(|| Self {
            plan: plan.clone(),
            ops,
            styles,
            checksum: plan.digest.into(),
            estimated_wire_bytes: Default::default(),
            wire_cache: Default::default(),
        })
    }
}

fn push_sort_fallback_ops_slice(
    slice: &[Arc<Op>],
    profile: SortFallbackProfile,
    out: &mut Vec<Arc<PreparedPayload>>,
) {
    if slice.is_empty() {
        return;
    }
    match profile {
        SortFallbackProfile::CompactV8Lz4 | SortFallbackProfile::CompactV7Deflate => {
            let allow_utf16_tag = matches!(profile, SortFallbackProfile::CompactV8Lz4);
            let codec = if allow_utf16_tag {
                WireCompression::Lz4
            } else {
                WireCompression::Deflate
            };
            let frames = if slice.len() == 1 {
                sheetcore::sync::encode_arc_ops_compact_frames(slice, allow_utf16_tag)
            } else {
                let refs: Vec<&Op> = slice.iter().map(Arc::as_ref).collect();
                sheetcore::sync::encode_snapshot_chunk_ref_compact_frames(
                    &refs,
                    false,
                    allow_utf16_tag,
                )
            };
            for raw in frames {
                out.push(sheetcore::wire::prepare_compact_payload_with_codec(raw, codec));
            }
        }
        SortFallbackProfile::JsonPaletteDeflate | SortFallbackProfile::JsonPlainDeflate => {
            let line = if slice.len() == 1 {
                serde_json::to_string(&Msg::Op((*slice[0]).clone()))
            } else {
                let refs: Vec<&Op> = slice.iter().map(Arc::as_ref).collect();
                serde_json::to_string(&sheetcore::sync::SnapshotChunkRef {
                    t: "SnapshotChunk",
                    ops: &refs,
                    last: false,
                })
            };
            if let Ok(line) = line {
                out.push(sheetcore::wire::prepare_payload_with_codec(
                    &line,
                    WireCompression::Deflate,
                ));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_sort_fallback_palette_styles_chunk(
    site: u32,
    sheet: usize,
    palette_arcs: &[Arc<CellStyle>],
    chunk: &[(u32, u32, u32)],
    pidx_to_local: &mut [u16],
    used_pidxs: &mut Vec<usize>,
    profile: SortFallbackProfile,
    out: &mut Vec<Arc<PreparedPayload>>,
) {
    if chunk.is_empty() {
        return;
    }
    let mut local_palette: Vec<CellStyle> = Vec::new();
    let mut local_items: Vec<(u32, u32, u16)> = Vec::with_capacity(chunk.len());
    for &(row, col, pidx) in chunk {
        let pidx_usize = pidx as usize;
        let Some(st_arc) = palette_arcs.get(pidx_usize) else {
            continue;
        };
        let local_idx = if pidx_to_local[pidx_usize] != u16::MAX {
            pidx_to_local[pidx_usize]
        } else {
            let idx = u16::try_from(local_palette.len())
                .expect("STYLE_PALETTE_CHUNK_ITEMS fits in u16");
            local_palette.push((**st_arc).clone());
            pidx_to_local[pidx_usize] = idx;
            used_pidxs.push(pidx_usize);
            idx
        };
        local_items.push((row, col, local_idx));
    }
    for idx in used_pidxs.drain(..) {
        pidx_to_local[idx] = u16::MAX;
    }
    if local_items.is_empty() {
        return;
    }
    let msg = Msg::StylePaletteOp {
        site,
        sheet,
        ts: 0,
        palette: local_palette,
        items: local_items,
    };
    match profile {
        SortFallbackProfile::CompactV8Lz4 | SortFallbackProfile::CompactV7Deflate => {
            let allow_v8 = matches!(profile, SortFallbackProfile::CompactV8Lz4);
            let codec = if allow_v8 {
                WireCompression::Lz4
            } else {
                WireCompression::Deflate
            };
            let raw = sheetcore::sync::encode_msg_compact_for_gen(&msg, allow_v8);
            let pal_ok = if raw.first() == Some(&sheetcore::sync::COMPACT_TAG_STYLE_PALETTE_OP)
                && raw.len() >= 21
            {
                let pal_len = u32::from_le_bytes([raw[17], raw[18], raw[19], raw[20]]) as usize;
                pal_len <= SORT_FALLBACK_MAX_COMPACT_PALETTE_JSON
            } else {
                raw.len() <= SORT_FALLBACK_MAX_PLAIN_LINE
            };
            if !pal_ok && chunk.len() > 1 {
                let mid = chunk.len() / 2;
                push_sort_fallback_palette_styles_chunk(
                    site,
                    sheet,
                    palette_arcs,
                    &chunk[..mid],
                    pidx_to_local,
                    used_pidxs,
                    profile,
                    out,
                );
                push_sort_fallback_palette_styles_chunk(
                    site,
                    sheet,
                    palette_arcs,
                    &chunk[mid..],
                    pidx_to_local,
                    used_pidxs,
                    profile,
                    out,
                );
                return;
            }
            out.push(sheetcore::wire::prepare_compact_payload_with_codec(raw, codec));
        }
        SortFallbackProfile::JsonPaletteDeflate => {
            if let Ok(line) = serde_json::to_string(&msg)
                && line.len() <= SORT_FALLBACK_MAX_PLAIN_LINE
            {
                out.push(sheetcore::wire::prepare_payload_with_codec(
                    &line,
                    WireCompression::Deflate,
                ));
                return;
            }
            if chunk.len() > 1 {
                let mid = chunk.len() / 2;
                push_sort_fallback_palette_styles_chunk(
                    site,
                    sheet,
                    palette_arcs,
                    &chunk[..mid],
                    pidx_to_local,
                    used_pidxs,
                    profile,
                    out,
                );
                push_sort_fallback_palette_styles_chunk(
                    site,
                    sheet,
                    palette_arcs,
                    &chunk[mid..],
                    pidx_to_local,
                    used_pidxs,
                    profile,
                    out,
                );
            }
        }
        SortFallbackProfile::JsonPlainDeflate => {}
    }
}

fn push_sort_fallback_plain_styles(
    site: u32,
    sheet: usize,
    palette_arcs: &[Arc<CellStyle>],
    entries: &[(u32, u32, u32)],
    out: &mut Vec<Arc<PreparedPayload>>,
) {
    #[derive(serde::Serialize)]
    struct PlainStyleOpRef<'a> {
        t: &'static str,
        site: u32,
        sheet: usize,
        ts: u64,
        items: &'a [(u32, u32, &'a CellStyle)],
    }

    let mut encoded_sizes: Vec<Option<usize>> = vec![None; palette_arcs.len()];
    let mut from = 0usize;
    while from < entries.len() {
        let mut refs: Vec<(u32, u32, &CellStyle)> = Vec::new();
        let mut bytes: usize = 128;
        for &(row, col, pidx) in &entries[from..] {
            let pidx_usize = pidx as usize;
            let Some(style) = palette_arcs.get(pidx_usize).map(Arc::as_ref) else {
                break;
            };
            let cost = *encoded_sizes[pidx_usize].get_or_insert_with(|| {
                serde_json::to_vec(style).map_or(usize::MAX, |s| s.len().saturating_add(28))
            });
            if !refs.is_empty() && bytes.saturating_add(cost) > SORT_FALLBACK_MAX_PLAIN_LINE {
                break;
            }
            refs.push((row, col, style));
            bytes = bytes.saturating_add(cost);
            if refs.len() >= sheetcore::sync::LIVE_OP_BATCH {
                break;
            }
        }
        if refs.is_empty() {
            from += 1;
            continue;
        }
        let mut count = refs.len();
        loop {
            let frame = PlainStyleOpRef {
                t: "StyleOp",
                site,
                sheet,
                ts: 0,
                items: &refs[..count],
            };
            if let Ok(line) = serde_json::to_string(&frame)
                && line.len() <= SORT_FALLBACK_MAX_PLAIN_LINE
            {
                out.push(sheetcore::wire::prepare_payload_with_codec(
                    &line,
                    WireCompression::Deflate,
                ));
                from += count;
                break;
            }
            if count == 1 {
                from += 1;
                break;
            }
            count /= 2;
        }
    }
}

fn digest(ops: &[Arc<Op>], styles: &SortStyles) -> [u8; 32] {
    const FLUSH_AT: usize = 8 * 1024;
    struct ChunkHasher {
        hash: Sha256,
        buf: Vec<u8>,
    }
    impl ChunkHasher {
        fn new() -> Self {
            Self {
                hash: Sha256::new(),
                buf: Vec::with_capacity(FLUSH_AT + 256),
            }
        }
        #[inline]
        fn flush_if_full(&mut self) {
            if self.buf.len() >= FLUSH_AT {
                self.hash.update(&self.buf);
                self.buf.clear();
            }
        }
        #[inline]
        fn write(&mut self, data: &[u8]) {
            if self.buf.len() + data.len() > FLUSH_AT {
                if !self.buf.is_empty() {
                    self.hash.update(&self.buf);
                    self.buf.clear();
                }
                if data.len() >= FLUSH_AT {
                    self.hash.update(data);
                    return;
                }
            }
            self.buf.extend_from_slice(data);
        }
        #[inline]
        fn write_bytes(&mut self, value: &[u8]) {
            self.write(&(value.len() as u64).to_le_bytes());
            self.write(value);
        }
        fn finalize(mut self) -> [u8; 32] {
            if !self.buf.is_empty() {
                self.hash.update(&self.buf);
            }
            self.hash.finalize().into()
        }
    }

    let mut hasher = ChunkHasher::new();
    hasher.write(&(ops.len() as u64).to_le_bytes());
    for op in ops {
        let mut hdr = [0u8; 28];
        hdr[0..8].copy_from_slice(&(op.sheet as u64).to_le_bytes());
        hdr[8..12].copy_from_slice(&op.row.to_le_bytes());
        hdr[12..16].copy_from_slice(&op.col.to_le_bytes());
        hdr[16..20].copy_from_slice(&op.site.to_le_bytes());
        hdr[20..28].copy_from_slice(&op.ts.to_le_bytes());
        hasher.write(&hdr);
        match &op.value {
            ValueWire::Empty => hasher.write(&[0]),
            ValueWire::Number(n) => {
                let mut nb = [0u8; 9];
                nb[0] = 1;
                nb[1..9].copy_from_slice(&n.to_bits().to_le_bytes());
                hasher.write(&nb);
            }
            ValueWire::Text(s) => {
                if let Some(units) = s.unpaired_units() {
                    hasher.write(&[5]);
                    hasher.write(&(units.len() as u64).to_le_bytes());
                    for unit in units {
                        hasher.write(&unit.to_le_bytes());
                    }
                } else {
                    hasher.write(&[2]);
                    hasher.write_bytes(s.as_bytes());
                }
            }
            ValueWire::Bool(b) => hasher.write(&[3, *b as u8]),
            ValueWire::Error(s) => {
                hasher.write(&[4]);
                hasher.write_bytes(s.as_bytes());
            }
        }
        if let Some(f) = &op.formula {
            hasher.write(&[1]);
            hasher.write_bytes(f.as_bytes());
        } else {
            hasher.write(&[0]);
        }
        hasher.flush_if_full();
    }
    // 调色板已按唯一 CellStyle 去重：每条唯一样式仅序列化一次 JSON，零哈希/零克隆，摘要与逐格完全一致。
    let palette_json: Vec<Vec<u8>> = styles
        .palette()
        .iter()
        .map(|s| serde_json::to_vec(s.as_ref()).expect("serializable style"))
        .collect();
    for &(r, c, idx) in styles.entries() {
        let mut rc = [0u8; 8];
        rc[0..4].copy_from_slice(&r.to_le_bytes());
        rc[4..8].copy_from_slice(&c.to_le_bytes());
        hasher.write(&rc);
        hasher.write_bytes(&palette_json[idx as usize]);
        hasher.flush_if_full();
    }
    hasher.finalize()
}

#[inline]
fn same_value_wire(a: &sheetcore::Value, b: &sheetcore::Value) -> bool {
    match (a, b) {
        (sheetcore::Value::Error(ea), sheetcore::Value::Error(eb)) => ea.text() == eb.text(),
        _ => a == b,
    }
}

pub(crate) fn from_sheet(
    sh: &sheetcore::Sheet,
    palette: &sheetcore::style::StyleTable,
    plan: &SortPermutation,
    pending: impl Fn() -> bool,
) -> Option<SortBatch> {
    if !plan.valid() {
        return None;
    }
    let (r1, c1, r2, c2) = plan.region;
    let active_offsets: Option<Vec<u32>> = if !plan.horizontal
        && !sh.row_styles.intersects_range(r1, r2)
    {
        // Vertical sort moves `(src_row, c) -> (dst_row, c)` within the same column `c`.
        // Orthogonal `col_styles` are identical for `src_row` and `dst_row`, so empty columns
        // with only a column default style are strict no-ops and must NOT be scanned.
        let offset_len = (c2 - c1 + 1) as usize;
        let mut used = vec![false; offset_len];
        let mut count = 0usize;
        for (k, _) in sh.iter_rect(plan.region) {
            if !std::mem::replace(&mut used[(k.col - c1) as usize], true) {
                count += 1;
                if count == offset_len {
                    break;
                }
            }
        }
        if count < offset_len {
            for (k, _) in sh.styles.iter_rect(plan.region) {
                if !std::mem::replace(&mut used[(k.col - c1) as usize], true) {
                    count += 1;
                    if count == offset_len {
                        break;
                    }
                }
            }
        }
        Some(
            used.into_iter()
                .enumerate()
                .filter_map(|(i, on)| on.then_some(c1 + i as u32))
                .collect(),
        )
    } else if plan.horizontal && !sh.col_styles.intersects_range(c1, c2) {
        // Symmetric fast path for horizontal sorts: orthogonal `row_styles` are identical
        // across columns within the same row, so empty rows with only row styles are no-ops.
        let offset_len = (r2 - r1 + 1) as usize;
        let mut used = vec![false; offset_len];
        let mut count = 0usize;
        for (k, _) in sh.iter_rect(plan.region) {
            if !std::mem::replace(&mut used[(k.row - r1) as usize], true) {
                count += 1;
                if count == offset_len {
                    break;
                }
            }
        }
        if count < offset_len {
            for (k, _) in sh.styles.iter_rect(plan.region) {
                if !std::mem::replace(&mut used[(k.row - r1) as usize], true) {
                    count += 1;
                    if count == offset_len {
                        break;
                    }
                }
            }
        }
        Some(
            used.into_iter()
                .enumerate()
                .filter_map(|(i, on)| on.then_some(r1 + i as u32))
                .collect(),
        )
    } else {
        None
    };

    let (first, start, end) = if plan.horizontal {
        (c1, r1, r2)
    } else {
        (r1, c1, c2)
    };
    let coords = |line, offset| {
        if plan.horizontal {
            (offset, line)
        } else {
            (line, offset)
        }
    };
    let no_spills = sh.spilled.is_empty();
    let has_row_styles = !sh.row_styles.is_empty();
    let has_col_styles = !sh.col_styles.is_empty();
    let style_of_fast = |r: u32, c: u32| -> u16 {
        if !has_row_styles && !has_col_styles {
            sh.styles
                .get(&sheetcore::CellRef::new(r, c))
                .copied()
                .unwrap_or(0)
        } else {
            sh.style_of(r, c)
        }
    };

    let moved_lines = plan
        .order
        .iter()
        .enumerate()
        .filter(|&(i, &src)| first + i as u32 != src)
        .count();
    let width = active_offsets
        .as_ref()
        .map_or((end - start + 1) as usize, Vec::len);
    let mut ops = Vec::with_capacity(moved_lines.saturating_mul(width).min(2_000_000));
    let mut styles = SortStyles::new();
    let mut sid_to_palette: Vec<u32> = vec![u32::MAX; palette.len().max(1)];
    let empty_val = sheetcore::Value::Empty;

    for (i, &src) in plan.order.iter().enumerate() {
        if i % 64 == 0 && !pending() {
            return None;
        }
        let dst = first + i as u32;
        if dst == src {
            continue;
        }
        let shift = i64::from(dst) - i64::from(src);
        let mut visit_offset = |step: usize, offset: u32| -> Option<()> {
            if step != 0 && step % 2048 == 0 && !pending() {
                return None;
            }
            let (r, c) = coords(src, offset);
            let (row, col) = coords(dst, offset);
            let src_sid = style_of_fast(r, c);
            let dst_sid = style_of_fast(row, col);
            let same_style =
                src_sid == dst_sid || palette.get(src_sid) == palette.get(dst_sid);

            let (value, formula) = if no_spills {
                let src_view = sh.get_view(r, c);
                let dst_view = sh.get_view(row, col);
                let src_formula_arc = src_view.as_ref().and_then(|v| v.formula_arc());
                let dst_formula_str = dst_view.as_ref().and_then(|v| v.formula());
                let translated_formula: Option<Arc<str>> = src_formula_arc.map(|f| {
                    let translated = sheetcore::refs::translate(
                        f,
                        if plan.horizontal { 0 } else { shift },
                        if plan.horizontal { shift } else { 0 },
                        &plan.name,
                    );
                    if translated == **f {
                        f.clone()
                    } else {
                        Arc::<str>::from(translated)
                    }
                });
                let same_formula = translated_formula.as_deref() == dst_formula_str;
                let src_val = src_view.as_ref().map(|v| v.value());
                let dst_val = dst_view.as_ref().map(|v| v.value());
                let src_vref = src_val.as_deref().unwrap_or(&empty_val);
                let dst_vref = dst_val.as_deref().unwrap_or(&empty_val);
                let same_v = same_value_wire(src_vref, dst_vref);
                if same_v && same_formula && same_style {
                    return Some(());
                }
                (ValueWire::from(src_vref), translated_formula)
            } else {
                let src_cell = sh.authored_input(r, c);
                let dst_cell = sh.authored_input(row, col);
                let src_formula = src_cell.as_deref().and_then(|v| v.formula.clone());
                let dst_formula = dst_cell.as_deref().and_then(|v| v.formula.as_deref());
                let translated_formula = src_formula.map(|f| {
                    let translated = sheetcore::refs::translate(
                        &f,
                        if plan.horizontal { 0 } else { shift },
                        if plan.horizontal { shift } else { 0 },
                        &plan.name,
                    );
                    if translated == *f {
                        f
                    } else {
                        Arc::<str>::from(translated)
                    }
                });
                let same_formula = translated_formula.as_deref() == dst_formula;
                let src_vref = src_cell.as_deref().map_or(&empty_val, |v| &v.value);
                let dst_vref = dst_cell.as_deref().map_or(&empty_val, |v| &v.value);
                let same_v = same_value_wire(src_vref, dst_vref);
                if same_v && same_formula && same_style {
                    return Some(());
                }
                (ValueWire::from(src_vref), translated_formula)
            };

            if !same_style {
                let sid_idx = src_sid as usize;
                if sid_idx >= sid_to_palette.len() {
                    sid_to_palette.resize(sid_idx + 1, u32::MAX);
                }
                let pidx = if sid_to_palette[sid_idx] != u32::MAX {
                    sid_to_palette[sid_idx]
                } else {
                    let idx = styles.intern_style(palette.get(src_sid).clone());
                    sid_to_palette[sid_idx] = idx;
                    idx
                };
                styles.push_indexed(row, col, pidx);
            }
            let ts = plan.first_ts.checked_add(ops.len() as u64)?;
            if ts > sheetcore::sync::MAX_LOGICAL_TS {
                return None;
            }
            ops.push(Arc::new(Op {
                sheet: plan.sheet,
                row,
                col,
                value,
                formula,
                ts,
                site: plan.site,
            }));
            Some(())
        };
        if let Some(offsets) = active_offsets.as_deref() {
            for (step, &offset) in offsets.iter().enumerate() {
                visit_offset(step, offset)?;
            }
        } else {
            for (step, offset) in (start..=end).enumerate() {
                visit_offset(step, offset)?;
            }
        }
    }
    (digest(&ops, &styles) == plan.digest).then(|| SortBatch {
        plan: plan.clone(),
        ops,
        styles,
        checksum: plan.digest.into(),
        estimated_wire_bytes: Default::default(),
        wire_cache: Default::default(),
    })
}

// Persistent ordered maps give sort workers a stable view in constant time.
// A regular edit copies only the path to that key when a worker holds a snapshot.
type Key = (usize, u32, u32);
pub(crate) type Grid<V> = immutable_chunkmap::map::MapM<Key, Arc<V>>;
pub(crate) type SharedGrid<V> = Arc<std::sync::Mutex<Arc<Grid<V>>>>;
pub(crate) type SharedBaseline = Arc<std::sync::Mutex<Option<Arc<sheetcore::sync::BaselineBook>>>>;

/// Sorted, non-overlapping span-compressed row/column default styles for a sheet.
#[derive(Clone, Debug, Default)]
pub(crate) struct SheetAxisStyles {
    pub rows: Vec<(u32, u32, Arc<CellStyle>)>,
    pub cols: Vec<(u32, u32, Arc<CellStyle>)>,
}

impl SheetAxisStyles {
    #[inline]
    fn lookup_span(spans: &[(u32, u32, Arc<CellStyle>)], idx: u32) -> Option<&Arc<CellStyle>> {
        let pos = spans.partition_point(|&(_, hi, _)| hi < idx);
        spans
            .get(pos)
            .filter(|&&(lo, hi, _)| idx >= lo && idx <= hi)
            .map(|(_, _, st)| st)
    }

    #[inline]
    fn spans_intersect(spans: &[(u32, u32, Arc<CellStyle>)], lo: u32, hi: u32) -> bool {
        let pos = spans.partition_point(|&(_, span_hi, _)| span_hi < lo);
        spans
            .get(pos)
            .is_some_and(|&(span_lo, _, _)| span_lo <= hi)
    }

    #[inline]
    pub fn get(&self, row: u32, col: u32) -> Option<&Arc<CellStyle>> {
        Self::lookup_span(&self.rows, row).or_else(|| Self::lookup_span(&self.cols, col))
    }

    #[inline]
    pub fn rows_intersect(&self, r1: u32, r2: u32) -> bool {
        Self::spans_intersect(&self.rows, r1, r2)
    }

    #[inline]
    pub fn cols_intersect(&self, c1: u32, c2: u32) -> bool {
        Self::spans_intersect(&self.cols, c1, c2)
    }
}

pub(crate) type AxisStylesMap = Arc<std::collections::HashMap<usize, SheetAxisStyles>>;

#[derive(Clone)]
pub(crate) struct RoomGrids {
    pub baseline: Option<Arc<sheetcore::sync::BaselineBook>>,
    pub axis_styles: AxisStylesMap,
    pub cells: Arc<Grid<Op>>,
    pub delta: Arc<Grid<Op>>,
    pub styles: Arc<Grid<CellStyle>>,
    pub delta_styles: Arc<Grid<CellStyle>>,
}

impl RoomGrids {
    pub fn capture(
        baseline: &SharedBaseline,
        axis_styles: AxisStylesMap,
        cells: &SharedGrid<Op>,
        delta: &SharedGrid<Op>,
        styles: &SharedGrid<CellStyle>,
        delta_styles: &SharedGrid<CellStyle>,
    ) -> Self {
        Self {
            baseline: baseline.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            axis_styles,
            cells: cells.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            delta: delta.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            styles: styles.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            delta_styles: delta_styles.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }

    pub fn expand(&self, plan: &SortPermutation) -> Option<SortBatch> {
        if !plan.valid() {
            return None;
        }
        let (r1, c1, r2, c2) = plan.region;
        let default = self.baseline.as_ref().map_or_else(
            || Arc::new(CellStyle::default_dark()),
            |b| Arc::new(b.styles.get(0).clone()),
        );
        let (offset_start, offset_end) = if plan.horizontal { (r1, r2) } else { (c1, c2) };
        let offset_len = (offset_end - offset_start + 1) as usize;
        let mut occupied_offset = vec![false; offset_len];
        let mut occupied_count = 0usize;
        let mark_slot = |occupied: &mut [bool], count: &mut usize, r: u32, c: u32| {
            let off = if plan.horizontal { r } else { c };
            let slot = &mut occupied[(off - offset_start) as usize];
            if !*slot {
                *slot = true;
                *count += 1;
            }
        };

        let sheet_axis = self.axis_styles.get(&plan.sheet);
        let mut fill_all_offsets = false;
        if let Some(ax) = sheet_axis {
            if plan.horizontal {
                if ax.cols_intersect(c1, c2) {
                    fill_all_offsets = true;
                }
                // Orthogonal `ax.rows` give identical styles across columns in the same row,
                // so empty rows without cells or explicit styles are no-ops and stay excluded.
            } else if ax.rows_intersect(r1, r2) {
                fill_all_offsets = true;
            }
            // Orthogonal `ax.cols` give identical styles across rows in the same column,
            // so empty columns without cells or explicit styles are no-ops and stay excluded.
        }

        let mut has_cell_overlay = false;
        for (&(_, r, c), _) in self
            .cells
            .range((plan.sheet, r1, c1)..=(plan.sheet, r2, c2))
        {
            if (c1..=c2).contains(&c) {
                has_cell_overlay = true;
                if !fill_all_offsets {
                    mark_slot(&mut occupied_offset, &mut occupied_count, r, c);
                }
            }
        }

        let mut has_style_overlay = false;
        for (&(_, r, c), _) in self
            .styles
            .range((plan.sheet, r1, c1)..=(plan.sheet, r2, c2))
        {
            if (c1..=c2).contains(&c) {
                has_style_overlay = true;
                if !fill_all_offsets {
                    mark_slot(&mut occupied_offset, &mut occupied_count, r, c);
                }
            }
        }

        let mut has_delta_style_overlay = false;
        for (&(_, r, c), _) in self
            .delta_styles
            .range((plan.sheet, r1, c1)..=(plan.sheet, r2, c2))
        {
            if (c1..=c2).contains(&c) {
                has_delta_style_overlay = true;
                if !fill_all_offsets {
                    mark_slot(&mut occupied_offset, &mut occupied_count, r, c);
                }
            }
        }

        if fill_all_offsets {
            occupied_offset.fill(true);
        } else if let Some(base) = &self.baseline {
            if occupied_count < offset_len {
                base.for_each_cell_in_rect(plan.sheet, plan.region, |r, c, _| {
                    if occupied_count < offset_len {
                        mark_slot(&mut occupied_offset, &mut occupied_count, r, c);
                    }
                });
            }
            if occupied_count < offset_len {
                base.for_each_style_in_rect(plan.sheet, plan.region, |r, c, _| {
                    if occupied_count < offset_len {
                        mark_slot(&mut occupied_offset, &mut occupied_count, r, c);
                    }
                });
            }
        }

        let active_offsets: Vec<u32> = occupied_offset
            .into_iter()
            .enumerate()
            .filter_map(|(i, used)| used.then_some(offset_start + i as u32))
            .collect();

        let style_cap = self.baseline.as_ref().map_or(0, |b| b.styles.len());
        let mut style_id_cache: Vec<Option<Arc<CellStyle>>> = vec![None; style_cap];

        SortBatch::expand_while(
            plan,
            Some(&active_offsets),
            |r, c| {
                let (val, formula) = if has_cell_overlay
                    && let Some(op) = self.cells.get(&(plan.sheet, r, c))
                {
                    if matches!(op.value, ValueWire::Empty) && op.formula.is_none() {
                        (ValueWire::Empty, None)
                    } else {
                        (op.value.clone(), op.formula.clone())
                    }
                } else if let Some(base) = &self.baseline
                    && let Some(vf) = base.cell_value_wire(plan.sheet, r, c)
                {
                    vf
                } else {
                    (ValueWire::Empty, None)
                };

                let st = if has_style_overlay
                    && let Some(explicit) = self.styles.get(&(plan.sheet, r, c))
                {
                    explicit.clone()
                } else if has_delta_style_overlay
                    && self.delta_styles.get(&(plan.sheet, r, c)).is_some()
                {
                    // A `delta_styles` entry absent from `styles` is an explicit clear marker
                    // written by CellShift/RoomTx/PivotSync: mask `baseline` and inherit axis/default.
                    if let Some(axis_st) = sheet_axis.and_then(|ax| ax.get(r, c)) {
                        axis_st.clone()
                    } else {
                        default.clone()
                    }
                } else if let Some(base) = &self.baseline
                    && let Some(sid) = base.cell_style_id(plan.sheet, r, c)
                {
                    let idx = sid as usize;
                    if idx >= style_id_cache.len() {
                        style_id_cache.resize(idx + 1, None);
                    }
                    style_id_cache[idx]
                        .get_or_insert_with(|| Arc::new(base.styles.get(sid).clone()))
                        .clone()
                } else if let Some(axis_st) = sheet_axis.and_then(|ax| ax.get(r, c)) {
                    axis_st.clone()
                } else {
                    default.clone()
                };
                (val, formula, st)
            },
            || true,
        )
    }

    pub fn apply(&self, batch: &SortBatch) -> Self {
        let mut next = self.clone();
        let sheet = batch.plan.sheet;
        let ops = &batch.ops;
        let palette = batch.styles.palette();
        let style_entries = batch.styles.entries();
        if ops.len() + style_entries.len() >= 4_096 {
            let cells = &mut next.cells;
            let delta = &mut next.delta;
            let styles = &mut next.styles;
            let delta_styles = &mut next.delta_styles;
            std::thread::scope(|s| {
                if !ops.is_empty() {
                    s.spawn(move || {
                        let map = Arc::make_mut(cells);
                        for op in ops {
                            upsert(map, op);
                        }
                    });
                    s.spawn(move || {
                        let map = Arc::make_mut(delta);
                        for op in ops {
                            upsert(map, op);
                        }
                    });
                }
                if !style_entries.is_empty() {
                    s.spawn(move || {
                        let map = Arc::make_mut(styles);
                        for &(r, c, pidx) in style_entries {
                            map.insert_cow((sheet, r, c), palette[pidx as usize].clone());
                        }
                    });
                    s.spawn(move || {
                        let map = Arc::make_mut(delta_styles);
                        for &(r, c, pidx) in style_entries {
                            map.insert_cow((sheet, r, c), palette[pidx as usize].clone());
                        }
                    });
                }
            });
            return next;
        }
        let cells = Arc::make_mut(&mut next.cells);
        let delta = Arc::make_mut(&mut next.delta);
        for op in ops {
            upsert(cells, op);
            upsert(delta, op);
        }
        let styles = Arc::make_mut(&mut next.styles);
        let delta_styles = Arc::make_mut(&mut next.delta_styles);
        for &(r, c, pidx) in style_entries {
            let key = (sheet, r, c);
            let style = palette[pidx as usize].clone();
            styles.insert_cow(key, style.clone());
            delta_styles.insert_cow(key, style);
        }
        next
    }

    // Caller holds the room ordering mutex across validation, publication and notification.
    pub fn publish(
        &self,
        next: &Self,
        cells: &SharedGrid<Op>,
        delta: &SharedGrid<Op>,
        styles: &SharedGrid<CellStyle>,
        delta_styles: &SharedGrid<CellStyle>,
    ) -> bool {
        let mut c = cells.lock().unwrap_or_else(|e| e.into_inner());
        let mut d = delta.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = styles.lock().unwrap_or_else(|e| e.into_inner());
        let mut ds = delta_styles.lock().unwrap_or_else(|e| e.into_inner());
        if !(Arc::ptr_eq(&c, &self.cells)
            && Arc::ptr_eq(&d, &self.delta)
            && Arc::ptr_eq(&s, &self.styles)
            && Arc::ptr_eq(&ds, &self.delta_styles))
        {
            return false;
        }
        *c = next.cells.clone();
        *d = next.delta.clone();
        *s = next.styles.clone();
        *ds = next.delta_styles.clone();
        true
    }
}

pub(crate) fn upsert(map: &mut Grid<Op>, op: &Arc<Op>) {
    let key = (op.sheet, op.row, op.col);
    if map
        .get(&key)
        .is_none_or(|v| (op.ts, op.site) > (v.ts, v.site))
    {
        map.insert_cow(key, op.clone());
    }
}

/// Iterate only affected suffixes. Keep original entries available until every
/// destination has been computed, including inserts that overlap existing keys.
pub(crate) fn shift_grid<V>(
    grid: &SharedGrid<V>,
    sheet: usize,
    op: &sheetcore::structural::Structural,
    mut relocate: impl FnMut(&mut Arc<V>, u32, u32),
) {
    use sheetcore::structural::Structural::*;
    let mut root = grid.lock().unwrap_or_else(|e| e.into_inner());
    let source = root.clone();
    let target = Arc::make_mut(&mut root);
    let mut moved = Vec::new();
    let mut shift = |first, last| {
        for (&key, value) in source.range(first..=last) {
            target.remove_cow(&key);
            if let Some((r, c)) = sheetcore::sync::shift_structural_coord(key.1, key.2, op) {
                let mut value = value.clone();
                relocate(&mut value, r, c);
                moved.push(((sheet, r, c), value));
            }
        }
    };
    let last = (sheet, u32::MAX, u32::MAX);
    match *op {
        InsertRows { at, .. } | DeleteRows { at, .. } => shift((sheet, at, 0), last),
        InsertCols { at: 0, .. } | DeleteCols { at: 0, .. } => shift((sheet, 0, 0), last),
        InsertCols { at, .. } | DeleteCols { at, .. } => {
            let mut from = 0;
            while let Some((&(_, row, _), _)) = source.range((sheet, from, 0)..=last).next() {
                shift((sheet, row, at), (sheet, row, u32::MAX));
                let Some(next) = row.checked_add(1) else {
                    break;
                };
                from = next;
            }
        }
    }
    for (key, value) in moved {
        target.insert_cow(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::SortTarget;
    use sheetcore::{
        Cell, Sheet, Value, Workbook,
        sheet_ops,
        structural::{Structural, apply_structural_wb},
    };

    #[test]
    fn phase5_bg_gate_net_sort_target_fences_coord_epoch_advance() {
        let _env = crate::test_env::TestEnv::new("phase5-bg-gate-net-sort");
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Other"));
        let doc = 77;
        let target = SortTarget::capture(doc, &wb, 0).expect("sheet 0 target");
        assert!(target.valid(doc, &wb));

        // Ordinary cell edits must NOT invalidate SortTarget.
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(3.0), formula: None });
        wb.sheet_mut(1).set(1, 1, Cell { value: Value::Number(9.0), formula: None });
        assert!(target.valid(doc, &wb));

        // Different doc_uid invalidates SortTarget.
        assert!(!target.valid(doc + 1, &wb));

        // Cross-sheet structural mutation advances wb.coord_epoch() without changing sheet 0's
        // coordinate_revision(); SortTarget must reject stale sort batches.
        let rev_before = wb.sheet(0).coordinate_revision();
        apply_structural_wb(&mut wb, 1, &Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(wb.sheet(0).coordinate_revision(), rev_before);
        assert!(!target.valid(doc, &wb));

        // Sheet tab rename/move also advances wb.coord_epoch() and invalidates SortTarget.
        let target2 = SortTarget::capture(doc, &wb, 0).unwrap();
        assert!(sheet_ops::rename_sheet(&mut wb, 1, "Renamed"));
        assert!(!target2.valid(doc, &wb));

        // Direct sheet-level structural mutation still fences via sheet coordinate_revision().
        let target3 = SortTarget::capture(doc, &wb, 0).unwrap();
        wb.sheet_mut(0).apply_structural(&Structural::InsertCols { at: 0, n: 1 });
        assert!(!target3.valid(doc, &wb));
    }

    #[test]
    fn sort_styles_palette_dedup_matches_flat_digest_and_compat_apis() {
        use super::{Grid, RoomGrids, SortBatch, SortStyles};
        use sheetcore::style::CellStyle;
        use sheetcore::sync::{Op, SortPermutation, ValueWire};
        use std::sync::Arc;

        let s0 = CellStyle::default();
        let s1 = CellStyle { bold: true, ..Default::default() };
        let s2 = CellStyle {
            fill: Some([0xDD, 0xEE, 0xFF]),
            format: "0.00".into(),
            ..Default::default()
        };
        let s3 = CellStyle { italic: true, underline: true, ..Default::default() };
        let palette_src = [s0, s1, s2, s3];

        let mut wb = Workbook::new_blank();
        let sids: Vec<u16> = palette_src
            .iter()
            .map(|st| wb.styles.intern(st.clone()))
            .collect();
        let n_rows = 400u32;
        for r in 0..n_rows {
            wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number((n_rows - r) as f64),
                    formula: None,
                },
            );
            wb.sheet_mut(0).set_style(r, 0, sids[(r as usize) % sids.len()]);
        }

        // Reverse rows [0..400)
        let order: Vec<u32> = (0..n_rows).rev().collect();
        let mut ops = Vec::with_capacity(n_rows as usize);
        let mut flat_styles = Vec::with_capacity(n_rows as usize);
        let mut compact_styles = SortStyles::new();
        let mut sid_map = std::collections::HashMap::new();
        for (dst, &src) in order.iter().enumerate() {
            let dst = dst as u32;
            let src_val = ValueWire::Number((n_rows - src) as f64);
            ops.push(Arc::new(Op {
                sheet: 0,
                row: dst,
                col: 0,
                value: src_val,
                formula: None,
                ts: 10 + dst as u64,
                site: 1,
            }));
            let src_sid = sids[(src as usize) % sids.len()];
            let dst_sid = sids[(dst as usize) % sids.len()];
            if src_sid != dst_sid {
                let st = wb.styles.get(src_sid).clone();
                flat_styles.push((dst, 0, st.clone()));
                let pidx = *sid_map
                    .entry(src_sid)
                    .or_insert_with(|| compact_styles.intern_style(st));
                compact_styles.push_indexed(dst, 0, pidx);
            }
        }
        assert!(compact_styles.len() >= 200);
        assert!(
            compact_styles.palette().len() <= palette_src.len(),
            "palette must deduplicate to <= {} unique styles, got {}",
            palette_src.len(),
            compact_styles.palette().len()
        );

        let plan = SortPermutation {
            structural_revision: 0,
            sheet: 0,
            name: wb.sheet(0).name.clone(),
            region: (0, 0, n_rows - 1, 0),
            horizontal: false,
            order,
            first_ts: 10,
            site: 1,
            digest: [0; 32],
        };
        let batch_compact = SortBatch::new(plan.clone(), ops.clone(), compact_styles);
        let batch_flat = SortBatch::new(plan, ops, flat_styles.clone());

        // Exact SHA-256 digest parity + PartialEq without materialization
        let offer_compact = batch_compact.offer();
        let offer_flat = batch_flat.offer();
        assert_eq!(offer_compact.digest, offer_flat.digest);
        assert_eq!(batch_compact.styles, batch_flat.styles);

        // `from_sheet` expands and matches exact digest & palette dedup
        let expanded = super::from_sheet(wb.sheet(0), &wb.styles, &offer_compact, || true)
            .expect("from_sheet expand must match offer digest");
        assert_eq!(expanded.styles, batch_compact.styles);
        assert!(expanded.styles.palette().len() <= palette_src.len());

        // `RoomGrids::apply` shares `Arc<CellStyle>` pointers directly from the palette
        let grids = RoomGrids {
            baseline: None,
            axis_styles: Default::default(),
            cells: Arc::new(Grid::new()),
            delta: Arc::new(Grid::new()),
            styles: Arc::new(Grid::new()),
            delta_styles: Arc::new(Grid::new()),
        };
        let next = grids.apply(&batch_compact);
        let first_entry = batch_compact.styles.entries()[0];
        let installed = next
            .styles
            .get(&(0, first_entry.0, first_entry.1))
            .expect("installed style");
        assert!(
            Arc::ptr_eq(installed, &batch_compact.styles.palette()[first_entry.2 as usize]),
            "RoomGrids::apply should share palette Arc<CellStyle> without per-cell cloning"
        );

        // Legacy `.iter()` / `.chunks()` materialize identical flat tuples
        let materialized: Vec<_> = batch_compact.styles.iter().cloned().collect();
        assert_eq!(materialized, flat_styles);
        let chunked: Vec<_> = batch_compact
            .styles
            .chunks(64)
            .flat_map(|c| c.iter().cloned())
            .collect();
        assert_eq!(chunked, flat_styles);
    }

    #[test]
    fn sort_batch_chunked_digest_direct_from_sheet_parallel_grids_and_single_pass_apply_match_reference() {
        use super::{Grid, RoomGrids, SortBatch, SortStyles};
        use sheetcore::style::CellStyle;
        use sheetcore::sync::{Op, SortPermutation, ValueWire};
        use sheetcore::{Cell, Value, Workbook};
        use std::sync::Arc;

        let mut wb = Workbook::new_blank();
        let palette_defs = [
            CellStyle { bold: true, ..Default::default() },
            CellStyle { italic: true, fill: Some([0xF1, 0xF5, 0xF9]), ..Default::default() },
            CellStyle { format: "#,##0.00".into(), color: [0x1D, 0x4E, 0xD8], ..Default::default() },
            CellStyle { underline: true, fill: Some([0xFE, 0xF3, 0xC7]), ..Default::default() },
        ];
        let sids: Vec<u16> = std::iter::once(0u16)
            .chain(palette_defs.iter().cloned().map(|s| wb.styles.intern(s)))
            .collect();

        // 2,400 rows × 3 cols = 7,200 cells (exceeds 4,096 threshold for parallel RoomGrids::apply
        // and exceeds 256 threshold for columnar single-pass apply_remote_sort_batch).
        let n_rows = 2_400u32;
        for r in 0..n_rows {
            let sh = wb.sheet_mut(0);
            sh.set(r, 0, Cell { value: Value::Number((n_rows - r) as f64), formula: None });
            if r % 5 != 0 {
                sh.set(r, 1, Cell { value: Value::Text(format!("t-{r}").into()), formula: None });
            }
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Number((n_rows - r) as f64 * 3.0),
                    formula: Some(format!("=A{}*3", r + 1).into()),
                },
            );
            let sid = sids[(r as usize) % sids.len()];
            if sid != 0 {
                sh.set_style(r, 0, sid);
                sh.set_style(r, 1, sid);
            }
        }

        let order: Vec<u32> = (0..n_rows).rev().collect();
        let mut plan = SortPermutation {
            structural_revision: 0,
            sheet: 0,
            name: wb.sheet(0).name.clone(),
            region: (0, 0, n_rows - 1, 2),
            horizontal: false,
            order: order.clone(),
            first_ts: 100,
            site: 2,
            digest: [0; 32],
        };

        // Reference expansion via `SortBatch::expand` closure
        let ref_ops_and_styles = {
            let sh = wb.sheet(0);
            let mut st_cache: std::collections::HashMap<u16, Arc<CellStyle>> = Default::default();
            let mut ops = Vec::new();
            let mut styles = SortStyles::new();
            for (i, &src) in order.iter().enumerate() {
                let dst = i as u32;
                if dst == src {
                    continue;
                }
                let shift = i64::from(dst) - i64::from(src);
                for col in 0..=2u32 {
                    let s_cell = sh.authored_input(src, col);
                    let d_cell = sh.authored_input(dst, col);
                    let s_sid = sh.style_of(src, col);
                    let d_sid = sh.style_of(dst, col);
                    let s_st = st_cache
                        .entry(s_sid)
                        .or_insert_with(|| Arc::new(wb.styles.get(s_sid).clone()))
                        .clone();
                    let d_st = st_cache
                        .entry(d_sid)
                        .or_insert_with(|| Arc::new(wb.styles.get(d_sid).clone()))
                        .clone();
                    let value = s_cell.as_deref().map_or(ValueWire::Empty, |c| (&c.value).into());
                    let before = d_cell.as_deref().map_or(ValueWire::Empty, |c| (&c.value).into());
                    let formula = s_cell.as_deref().and_then(|c| c.formula.clone()).map(|f| {
                        Arc::<str>::from(sheetcore::refs::translate(&f, shift, 0, &plan.name))
                    });
                    let prev_formula = d_cell.as_deref().and_then(|c| c.formula.clone());
                    let same_style = s_st == d_st;
                    if value == before && formula == prev_formula && same_style {
                        continue;
                    }
                    if !same_style {
                        let pidx = styles.intern_arc(&s_st);
                        styles.push_indexed(dst, col, pidx);
                    }
                    let ts = plan.first_ts + ops.len() as u64;
                    ops.push(Arc::new(Op {
                        sheet: 0,
                        row: dst,
                        col,
                        value,
                        formula,
                        ts,
                        site: plan.site,
                    }));
                }
            }
            SortBatch::new(plan.clone(), ops, styles)
        };
        let offer = ref_ops_and_styles.offer();
        plan.digest = offer.digest;

        // 1. Direct zero-HashMap `from_sheet` produces identical ops, styles, and chunked digest!
        let direct = super::from_sheet(wb.sheet(0), &wb.styles, &plan, || true)
            .expect("direct from_sheet must match reference digest");
        assert_eq!(direct.ops.len(), ref_ops_and_styles.ops.len());
        assert_eq!(direct.ops, ref_ops_and_styles.ops);
        assert_eq!(direct.styles, ref_ops_and_styles.styles);
        assert_eq!(direct.offer().digest, offer.digest);

        // 2. Parallel `RoomGrids::apply` (>= 4,096 items) populates all 4 CoW trees identically.
        assert!(direct.ops.len() + direct.styles.len() >= 4_096);
        let grids = RoomGrids {
            baseline: None,
            axis_styles: Default::default(),
            cells: Arc::new(Grid::new()),
            delta: Arc::new(Grid::new()),
            styles: Arc::new(Grid::new()),
            delta_styles: Arc::new(Grid::new()),
        };
        let applied_grids = grids.apply(&direct);
        assert_eq!(applied_grids.cells.len(), direct.ops.len());
        assert_eq!(applied_grids.delta.len(), direct.ops.len());
        assert_eq!(applied_grids.styles.len(), direct.styles.len());
        assert_eq!(applied_grids.delta_styles.len(), direct.styles.len());
        for op in direct.ops.iter().step_by(97) {
            let k = (0, op.row, op.col);
            assert_eq!(applied_grids.cells.get(&k).map(Arc::as_ref), Some(op.as_ref()));
            assert_eq!(applied_grids.delta.get(&k).map(Arc::as_ref), Some(op.as_ref()));
        }
        for &(r, c, pidx) in direct.styles.entries().iter().step_by(97) {
            let k = (0, r, c);
            let expected = &direct.styles.palette()[pidx as usize];
            assert!(Arc::ptr_eq(applied_grids.styles.get(&k).unwrap(), expected));
            assert!(Arc::ptr_eq(applied_grids.delta_styles.get(&k).unwrap(), expected));
        }

        // 3. Single-pass columnar `Workbook::apply_remote_sort_batch` matches cell-by-cell replay
        //    bit-for-bit (including out-of-order rows + duplicate target coords).
        let mut wb_batch = wb.clone();
        let mut wb_ref = wb.clone();
        let mut shuffled_ops = direct.ops.clone();
        shuffled_ops.reverse(); // force unsorted column-bucket sort path
        let (batch_changes, batch_sample, batch_seeds) = wb_batch.apply_remote_sort_batch(
            0,
            &shuffled_ops,
            direct.styles.palette(),
            direct.styles.entries(),
            16,
            64,
        );
        // Reference cell-by-cell replay on `wb_ref`
        let mut ref_sample = Vec::new();
        let mut ref_seeds = Vec::new();
        for op in &shuffled_ops {
            let cell = Cell {
                value: (&op.value).into(),
                formula: op.formula.clone(),
            };
            if ref_sample.len() < 16 {
                let old = wb_ref.sheet(0).get(op.row, op.col).map(|c| c.into_owned()).unwrap_or_default();
                ref_sample.push(sheetcore::revision::Change {
                    r: op.row,
                    c: op.col,
                    before: sheetcore::revision::Snap::from_cell(&old),
                    after: sheetcore::revision::Snap::from_cell(&cell),
                    before_style: None,
                    after_style: None,
                });
            }
            if ref_seeds.len() < 64 {
                ref_seeds.push((0, op.row, op.col));
            }
            wb_ref.sheet_mut(0).set(op.row, op.col, cell);
        }
        for &(r, c, pidx) in direct.styles.entries() {
            let sid = wb_ref.styles.intern((*direct.styles.palette()[pidx as usize]).clone());
            wb_ref.sheet_mut(0).set_style(r, c, sid);
        }
        assert_eq!(batch_changes, shuffled_ops.len());
        assert_eq!(batch_sample.len(), ref_sample.len());
        assert_eq!(batch_seeds, ref_seeds);
        for r in 0..n_rows {
            for c in 0..=2u32 {
                assert_eq!(
                    wb_batch.sheet(0).get(r, c).map(|v| v.into_owned()),
                    wb_ref.sheet(0).get(r, c).map(|v| v.into_owned()),
                    "batch vs ref cell mismatch at ({r},{c})"
                );
                assert_eq!(
                    wb_batch.styles.get(wb_batch.sheet(0).style_of(r, c)),
                    wb_ref.styles.get(wb_ref.sheet(0).style_of(r, c)),
                    "batch vs ref style mismatch at ({r},{c})"
                );
            }
        }
    }

    #[test]
    fn from_sheet_matches_expand_when_swapping_circular_and_ref_errors() {
        use super::{SortBatch, SortStyles};
        use sheetcore::formula::ErrKind;
        use sheetcore::sync::{Op, SortPermutation, ValueWire};
        use sheetcore::{Cell, CellRef, Value, Workbook};
        use std::sync::Arc;

        for with_spill in [false, true] {
            let mut wb = Workbook::new_blank();
            {
                let sh = wb.sheet_mut(0);
                // Row 0 & Row 1 differ in col 0 (sort key), while col 1 holds ErrKind::Circular
                // vs ErrKind::Ref (both serialize to ValueWire::Error("#REF!")).
                sh.set(0, 0, Cell { value: Value::Number(20.0), formula: None });
                sh.set(0, 1, Cell { value: Value::Error(ErrKind::Circular), formula: None });
                sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
                sh.set(1, 1, Cell { value: Value::Error(ErrKind::Ref), formula: None });
                if with_spill {
                    // Exercise both `no_spills == true` and `no_spills == false` branches in `from_sheet`.
                    sh.spilled.insert(CellRef::new(10, 10));
                }
            }

            // Build reference offer matching `SortBatch::expand` / `RoomGrids::expand` wire semantics:
            // col 1 maps both Circular and Ref to ValueWire::Error("#REF!"), so ONLY col 0 emits ops.
            let base_plan = SortPermutation {
                structural_revision: 0,
                sheet: 0,
                name: wb.sheet(0).name.clone(),
                region: (0, 0, 1, 1),
                horizontal: false,
                order: vec![1, 0],
                first_ts: 50,
                site: 1,
                digest: [0; 32],
            };
            let ref_ops = vec![
                Arc::new(Op {
                    sheet: 0,
                    row: 0,
                    col: 0,
                    value: ValueWire::Number(10.0),
                    formula: None,
                    ts: 50,
                    site: 1,
                }),
                Arc::new(Op {
                    sheet: 0,
                    row: 1,
                    col: 0,
                    value: ValueWire::Number(20.0),
                    formula: None,
                    ts: 51,
                    site: 1,
                }),
            ];
            let offer = SortBatch::new(base_plan, ref_ops.clone(), SortStyles::new()).offer();

            let via_expand = SortBatch::expand(&offer, |r, c| {
                let sh = wb.sheet(0);
                let cell = sh.authored_input(r, c);
                (
                    cell.as_deref().map_or(ValueWire::Empty, |v| (&v.value).into()),
                    cell.as_deref().and_then(|v| v.formula.clone()),
                    Arc::new(wb.styles.get(sh.style_of(r, c)).clone()),
                )
            })
            .expect("SortBatch::expand must match offer");

            let via_from_sheet = super::from_sheet(wb.sheet(0), &wb.styles, &offer, || true)
                .expect("from_sheet must treat ErrKind::Circular and ErrKind::Ref as ValueWire-equal");

            assert_eq!(via_from_sheet.ops, ref_ops, "with_spill={with_spill}");
            assert_eq!(via_from_sheet.ops, via_expand.ops, "with_spill={with_spill}");
            assert_eq!(via_from_sheet.styles, via_expand.styles, "with_spill={with_spill}");
            assert_eq!(via_from_sheet.offer().digest, offer.digest, "with_spill={with_spill}");
        }
    }

    #[test]
    fn sort_batch_prepared_offer_and_fallback_frames_share_single_encode_without_materializing_styles() {
        use super::{SortBatch, SortFallbackProfile, SortStyles};
        use sheetcore::model::CellText;
        use sheetcore::style::CellStyle;
        use sheetcore::sync::{
            COMPACT_TAG_JSON, COMPACT_TAG_SNAPSHOT_CHUNK, COMPACT_TAG_STYLE_PALETTE_OP, Msg, Op,
            SortPermutation, ValueWire, decode_msg_compact,
        };
        use sheetcore::wire::WireCompression;
        use std::sync::Arc;

        let base_row = 10_000u32;
        let n_rows = 240u32;
        let order: Vec<u32> = (base_row..base_row + n_rows).rev().collect();
        let unpaired_units = vec![0x0041u16, 0xD800, 0x0042, 0xDC00, 0x4E2D];
        let unpaired_text = CellText::from_utf16(unpaired_units.clone());
        assert_eq!(unpaired_text.unpaired_units(), Some(unpaired_units.as_slice()));

        let palette_defs = [
            CellStyle { bold: true, ..Default::default() },
            CellStyle { italic: true, fill: Some([0xEE, 0xF2, 0xFF]), ..Default::default() },
            CellStyle { format: "#,##0.00".into(), color: [0x1E, 0x40, 0xAF], ..Default::default() },
        ];
        let mut styles = SortStyles::new();
        let pidxs: Vec<u32> = palette_defs
            .iter()
            .cloned()
            .map(|st| styles.intern_style(st))
            .collect();

        let mut ops = Vec::with_capacity(n_rows as usize);
        let mut expected_styles = Vec::with_capacity(n_rows as usize);
        for offset in 0..n_rows {
            let r = base_row + offset;
            let value = if offset == 75 {
                ValueWire::Text(unpaired_text.clone())
            } else if offset % 2 == 0 {
                ValueWire::Number((n_rows - offset) as f64)
            } else {
                ValueWire::Text(format!("row-payload-text-{offset:04}").into())
            };
            ops.push(Arc::new(Op {
                sheet: 1,
                row: r,
                col: 2,
                value,
                formula: (offset % 10 == 0).then(|| Arc::<str>::from(format!("=A{}", r + 1))),
                ts: 1000 + offset as u64,
                site: 3,
            }));
            let pidx = pidxs[(offset as usize) % pidxs.len()];
            styles.push_indexed(r, 2, pidx);
            expected_styles.push((
                r,
                2,
                palette_defs[(offset as usize) % palette_defs.len()].clone(),
            ));
        }

        let plan = SortPermutation {
            structural_revision: 4,
            sheet: 1,
            name: "Sheet2".into(),
            region: (base_row, 2, base_row + n_rows - 1, 2),
            horizontal: false,
            order,
            first_ts: 1000,
            site: 3,
            digest: [0; 32],
        };
        let batch = SortBatch::new(plan, ops.clone(), styles);
        assert!(!batch.styles.is_materialized());

        // 1. prepared_offer shares single Arc<PreparedPayload> per codec and matches offer()
        let offer_lz4_a = batch.prepared_offer(true);
        let offer_lz4_b = batch.prepared_offer(true);
        let offer_def_a = batch.prepared_offer(false);
        let offer_def_b = batch.prepared_offer(false);
        assert!(Arc::ptr_eq(&offer_lz4_a, &offer_lz4_b));
        assert!(Arc::ptr_eq(&offer_def_a, &offer_def_b));
        assert!(!Arc::ptr_eq(&offer_lz4_a, &offer_def_a));
        assert!(!offer_lz4_a.is_compact_bin());
        assert!(!offer_def_a.is_compact_bin());
        assert_eq!(offer_lz4_a.compression(), WireCompression::Lz4);
        assert_eq!(offer_def_a.compression(), WireCompression::Deflate);

        let expected_offer = batch.offer();
        for payload in [&offer_lz4_a, &offer_def_a] {
            let plain = payload.decode_plain_bytes().expect("decode offer bytes");
            let msg: Msg = serde_json::from_slice(&plain).expect("parse SortPermutation JSON");
            match msg {
                Msg::SortPermutation(decoded) => {
                    assert_eq!(decoded.structural_revision, expected_offer.structural_revision);
                    assert_eq!(decoded.sheet, expected_offer.sheet);
                    assert_eq!(decoded.name, expected_offer.name);
                    assert_eq!(decoded.region, expected_offer.region);
                    assert_eq!(decoded.horizontal, expected_offer.horizontal);
                    assert_eq!(decoded.order, expected_offer.order);
                    assert_eq!(decoded.first_ts, expected_offer.first_ts);
                    assert_eq!(decoded.site, expected_offer.site);
                    assert_eq!(decoded.digest, expected_offer.digest);
                }
                other => panic!("expected SortPermutation, got {other:?}"),
            }
        }
        assert!(!batch.styles.is_materialized());

        // 2. CompactV8Lz4: shared Arc<[Arc<PreparedPayload>]>, LZ4 codec, single compact op frame
        //    with inline UTF-16 value_tag=6, StylePaletteOp compact frame, zero materialization.
        let v8_a = batch.prepared_fallback_frames(SortFallbackProfile::CompactV8Lz4);
        let v8_b = batch.prepared_fallback_frames(SortFallbackProfile::CompactV8Lz4);
        assert!(Arc::ptr_eq(&v8_a, &v8_b));
        assert_eq!(v8_a.len(), 2, "expected 1 compact op chunk + 1 compact StylePaletteOp");
        assert!(Arc::ptr_eq(&v8_a[0], &v8_b[0]));
        assert!(Arc::ptr_eq(&v8_a[1], &v8_b[1]));
        assert!(v8_a[0].is_compact_bin());
        assert!(v8_a[1].is_compact_bin());
        assert_eq!(v8_a[0].compression(), WireCompression::Lz4);
        assert_eq!(v8_a[1].compression(), WireCompression::Lz4);
        let raw_v8_ops = v8_a[0].decode_compact_bytes().expect("decode v8 ops");
        assert_eq!(raw_v8_ops[0], COMPACT_TAG_SNAPSHOT_CHUNK);
        let raw_v8_styles = v8_a[1].decode_compact_bytes().expect("decode v8 styles");
        assert_eq!(raw_v8_styles[0], COMPACT_TAG_STYLE_PALETTE_OP);

        // 3. CompactV7Deflate: isolates ONLY the 1 unpaired UTF-16 op at index 75 into JSON
        //    without downgrading the surrounding 239 normal ops, uses Deflate codec, zero materialization.
        let v7_a = batch.prepared_fallback_frames(SortFallbackProfile::CompactV7Deflate);
        let v7_b = batch.prepared_fallback_frames(SortFallbackProfile::CompactV7Deflate);
        assert!(Arc::ptr_eq(&v7_a, &v7_b));
        assert_eq!(
            v7_a.len(),
            4,
            "expected [0..75] binary + [75..76] JSON + [76..240] binary + 1 StylePaletteOp"
        );
        let v7_tags: Vec<u8> = v7_a
            .iter()
            .map(|p| p.decode_compact_bytes().expect("v7 compact")[0])
            .collect();
        assert_eq!(
            v7_tags,
            vec![
                COMPACT_TAG_SNAPSHOT_CHUNK,
                COMPACT_TAG_JSON,
                COMPACT_TAG_SNAPSHOT_CHUNK,
                COMPACT_TAG_STYLE_PALETTE_OP,
            ]
        );
        assert_eq!(v7_a[0].compression(), WireCompression::Deflate);
        assert_eq!(v7_a[2].compression(), WireCompression::Deflate);
        assert_eq!(v7_a[3].compression(), WireCompression::Deflate);

        // 4. JsonPaletteDeflate & JsonPlainDeflate: shared caching, Deflate codec, zero materialization.
        let json_pal_a = batch.prepared_fallback_frames(SortFallbackProfile::JsonPaletteDeflate);
        let json_pal_b = batch.prepared_fallback_frames(SortFallbackProfile::JsonPaletteDeflate);
        assert!(Arc::ptr_eq(&json_pal_a, &json_pal_b));
        assert_eq!(json_pal_a[0].compression(), WireCompression::Deflate);
        assert_eq!(json_pal_a[1].compression(), WireCompression::Deflate);

        let json_plain_a = batch.prepared_fallback_frames(SortFallbackProfile::JsonPlainDeflate);
        let json_plain_b = batch.prepared_fallback_frames(SortFallbackProfile::JsonPlainDeflate);
        assert!(Arc::ptr_eq(&json_plain_a, &json_plain_b));
        assert_eq!(json_plain_a[0].compression(), WireCompression::Deflate);
        assert_eq!(json_plain_a[1].compression(), WireCompression::Deflate);

        // None of the 4 profiles or offer paths ever triggered SortStyles::materialized!
        assert!(!batch.styles.is_materialized());

        // 5. Decode every profile's frames and verify exact op + style parity (including unpaired UTF-16).
        let expected_ops: Vec<Op> = ops.iter().map(|o| (**o).clone()).collect();
        for (profile, frames) in [
            (SortFallbackProfile::CompactV8Lz4, &v8_a),
            (SortFallbackProfile::CompactV7Deflate, &v7_a),
            (SortFallbackProfile::JsonPaletteDeflate, &json_pal_a),
            (SortFallbackProfile::JsonPlainDeflate, &json_plain_a),
        ] {
            let mut decoded_ops = Vec::new();
            let mut decoded_styles = Vec::new();
            let mut saw_palette_style = false;
            let mut saw_plain_style = false;
            for frame in frames.iter() {
                let msg = if frame.is_compact_bin() {
                    let raw = frame.decode_compact_bytes().expect("compact bytes");
                    decode_msg_compact(&raw).expect("decode compact msg")
                } else {
                    let plain = frame.decode_plain_bytes().expect("plain bytes");
                    serde_json::from_slice(&plain).expect("decode json msg")
                };
                match msg {
                    Msg::Op(op) => decoded_ops.push(op),
                    Msg::SnapshotChunk { ops: chunk, last } => {
                        assert!(!last, "fallback ops chunk must have last=false ({profile:?})");
                        decoded_ops.extend(chunk);
                    }
                    Msg::StylePaletteOp { site, sheet, ts, palette, items } => {
                        assert_eq!((site, sheet, ts), (3, 1, 0));
                        saw_palette_style = true;
                        let expanded = sheetcore::sync::decode_style_palette(&palette, &items)
                            .expect("valid palette refs");
                        decoded_styles.extend(expanded);
                    }
                    Msg::StyleOp { site, sheet, ts, items } => {
                        assert_eq!((site, sheet, ts), (3, 1, 0));
                        saw_plain_style = true;
                        decoded_styles.extend(items);
                    }
                    other => panic!("unexpected fallback msg for {profile:?}: {other:?}"),
                }
            }
            assert_eq!(decoded_ops, expected_ops, "ops mismatch for {profile:?}");
            match &decoded_ops[75].value {
                ValueWire::Text(t) => {
                    assert_eq!(t.unpaired_units(), Some(unpaired_units.as_slice()));
                }
                other => panic!("expected unpaired UTF-16 text at index 75, got {other:?}"),
            }
            assert_eq!(decoded_styles, expected_styles, "styles mismatch for {profile:?}");
            if matches!(profile, SortFallbackProfile::JsonPlainDeflate) {
                assert!(saw_plain_style && !saw_palette_style);
            } else {
                assert!(saw_palette_style && !saw_plain_style);
            }
        }
    }

    #[test]
    fn vertical_sort_on_ctrl_a_col_styled_sheet_skips_orthogonal_empty_columns() {
        use super::*;
        use sheetcore::style::CellStyle;
        use sheetcore::sync::{Op, SortPermutation, ValueWire};
        use std::sync::Arc;
        let mut wb = sheetcore::Workbook::new_blank();
        let mut bold = CellStyle::default();
        bold.bold = true;
        let bold_sid = wb.styles.intern(bold.clone());
        // Style all 16,384 columns (Ctrl+A column style) while only col 0 has 4 rows of data.
        wb.sheets[0].set_col_styles_ranges([(0, sheetcore::sync::MAX_COLS - 1, bold_sid)]);
        for (r, v) in [(0u32, 30.0), (1, 10.0), (2, 40.0), (3, 20.0)] {
            wb.sheets[0].set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(v),
                    formula: None,
                },
            );
        }
        let region = (0, 0, 3, sheetcore::sync::MAX_COLS - 1);
        let order = vec![1, 3, 0, 2];
        let mut plan = SortPermutation {
            structural_revision: 0,
            sheet: 0,
            name: wb.sheets[0].name.clone(),
            region,
            horizontal: false,
            order: order.clone(),
            first_ts: 10,
            site: 2,
            digest: [0; 32],
        };
        // Build reference batch directly on sheet via `from_sheet` (with expected digest).
        let mut ref_ops = Vec::new();
        for (i, &src) in order.iter().enumerate() {
            let dst = i as u32;
            let val = ValueWire::from(&wb.sheets[0].value(src, 0));
            ref_ops.push(Arc::new(Op {
                sheet: 0,
                row: dst,
                col: 0,
                value: val,
                formula: None,
                ts: 10 + i as u64,
                site: 2,
            }));
        }
        plan.digest = digest(&ref_ops, &SortStyles::new());
        let batch_sheet = from_sheet(&wb.sheets[0], &wb.styles, &plan, || true)
            .expect("from_sheet must match digest while skipping 16,383 empty col-styled cols");
        assert_eq!(batch_sheet.ops.len(), 4);
        assert!(batch_sheet.styles.is_empty());

        let base = Arc::new(sheetcore::sync::BaselineBook::from_workbook(1, &wb));
        let mut axis_map = std::collections::HashMap::new();
        axis_map.insert(
            0,
            SheetAxisStyles {
                rows: Vec::new(),
                cols: vec![(0, sheetcore::sync::MAX_COLS - 1, Arc::new(bold))],
            },
        );
        let grids = RoomGrids {
            baseline: Some(base),
            axis_styles: Arc::new(axis_map),
            cells: Arc::new(Grid::new()),
            delta: Arc::new(Grid::new()),
            styles: Arc::new(Grid::new()),
            delta_styles: Arc::new(Grid::new()),
        };
        let batch_room = grids
            .expand(&plan)
            .expect("RoomGrids::expand must skip orthogonal col_styles and match from_sheet");
        assert_eq!(batch_room.ops.len(), 4);
        assert!(batch_room.styles.is_empty());
    }

    #[test]
    fn h8_room_grids_expand_respects_delta_styles_clear_markers_ahead_of_baseline() {
        use super::{Grid, RoomGrids, SheetAxisStyles, SortStyles, digest};
        use sheetcore::style::CellStyle;
        use sheetcore::sync::{Op, SortPermutation, ValueWire};
        use std::sync::Arc;

        // Baseline has explicit red fill on (0, 0) and default on (1, 0).
        let mut wb = sheetcore::Workbook::new_blank();
        let red = CellStyle {
            fill: Some([220, 40, 40]),
            ..CellStyle::default_dark()
        };
        let red_sid = wb.styles.intern(red.clone());
        let axis_blue = CellStyle {
            fill: Some([30, 80, 200]),
            ..CellStyle::default_dark()
        };
        let axis_sid = wb.styles.intern(axis_blue.clone());
        wb.sheets[0].set_col_style(0, axis_sid);
        wb.sheets[0].set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(20.0), formula: None });
        wb.sheets[0].set(1, 0, sheetcore::Cell { value: sheetcore::Value::Number(10.0), formula: None });
        wb.sheets[0].set_style(0, 0, red_sid);
        let base = Arc::new(sheetcore::sync::BaselineBook::from_workbook(1, &wb));

        // Now simulate a CellShift/RoomTx clearing the explicit cell style on (0, 0):
        // Live sheet omits explicit style so (0, 0) inherits col axis style (`axis_blue`).
        wb.sheets[0].styles.remove(&sheetcore::CellRef::new(0, 0));

        // Build sort plan from the post-clear live sheet (swapping row 0 and row 1).
        let region = (0, 0, 1, 0);
        let order = vec![1, 0];
        let mut plan = SortPermutation {
            structural_revision: 0,
            sheet: 0,
            name: wb.sheets[0].name.clone(),
            region,
            horizontal: false,
            order: order.clone(),
            first_ts: 50,
            site: 2,
            digest: [0; 32],
        };
        let ref_ops = vec![
            Arc::new(Op {
                sheet: 0,
                row: 0,
                col: 0,
                value: ValueWire::Number(10.0),
                formula: None,
                ts: 50,
                site: 2,
            }),
            Arc::new(Op {
                sheet: 0,
                row: 1,
                col: 0,
                value: ValueWire::Number(20.0),
                formula: None,
                ts: 51,
                site: 2,
            }),
        ];
        // Both rows now have identical inherited `axis_blue` style, so `styles` is empty.
        plan.digest = digest(&ref_ops, &SortStyles::new());

        let mut delta_styles = Grid::new();
        delta_styles.insert_cow((0, 0, 0), Arc::new(CellStyle::default_dark()));
        let mut axis_map = std::collections::HashMap::new();
        axis_map.insert(
            0,
            SheetAxisStyles {
                rows: Vec::new(),
                cols: vec![(0, 0, Arc::new(axis_blue))],
            },
        );
        let grids = RoomGrids {
            baseline: Some(base),
            axis_styles: Arc::new(axis_map),
            cells: Arc::new(Grid::new()),
            delta: Arc::new(Grid::new()),
            styles: Arc::new(Grid::new()), // cleared from live `styles`
            delta_styles: Arc::new(delta_styles), // retained as clear marker
        };
        let batch = grids
            .expand(&plan)
            .expect("RoomGrids::expand must honor delta_styles clear marker and match digest");
        assert_eq!(batch.ops.len(), 2);
        assert!(
            batch.styles.is_empty(),
            "cleared baseline red style must not be resurrected into sort styles"
        );
    }

    #[test]
    fn m16_from_sheet_respects_spilled_cells_from_search_snapshot() {
        use super::{SortStyles, digest, from_sheet};
        use sheetcore::sync::{Op, SortPermutation, ValueWire};
        use std::sync::Arc;

        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(20.0), formula: None });
        wb.sheets[0].set(1, 0, sheetcore::Cell { value: sheetcore::Value::Number(10.0), formula: None });
        // Mark (0, 1) as a dynamic array spilled cache cell (authored input is empty).
        wb.sheets[0].set(0, 1, sheetcore::Cell { value: sheetcore::Value::Number(999.0), formula: None });
        wb.sheets[0].spilled.insert(sheetcore::CellRef::new(0, 1));

        let snap = wb.sheets[0].search_snapshot();
        let region = (0, 0, 1, 1);
        let order = vec![1, 0];
        let ref_ops = vec![
            Arc::new(Op {
                sheet: 0,
                row: 0,
                col: 0,
                value: ValueWire::Number(10.0),
                formula: None,
                ts: 100,
                site: 2,
            }),
            Arc::new(Op {
                sheet: 0,
                row: 1,
                col: 0,
                value: ValueWire::Number(20.0),
                formula: None,
                ts: 101,
                site: 2,
            }),
        ];
        // Spilled cell (0, 1) has empty authored input (same as (1, 1)), so it must NOT emit an Op.
        let plan = SortPermutation {
            structural_revision: 0,
            sheet: 0,
            name: wb.sheets[0].name.clone(),
            region,
            horizontal: false,
            order,
            first_ts: 100,
            site: 2,
            digest: digest(&ref_ops, &SortStyles::new()),
        };
        let batch = from_sheet(&snap, &wb.styles, &plan, || true)
            .expect("from_sheet on search_snapshot must ignore spilled cache values");
        assert_eq!(batch.ops.len(), 2);
        assert!(
            batch.ops.iter().all(|o| o.col == 0),
            "spilled cache cell must not be copied as authored value"
        );
    }
}
