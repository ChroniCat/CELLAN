//! Dispatch of incoming collaboration events to workbook and UI state.

use std::sync::Arc;

use crate::*;
use crate::document_tasks::JoinStep;

// Bound the number of live chunks merged into a single UI pass. Stop only
// between complete events. Room transactions, sort commits and snapshot
// barriers must remain indivisible and in the same FIFO as cell/style edits.
const NET_FRAME_ITEMS: usize = 8 * sheetcore::sync::LIVE_OP_BATCH;
const NET_FRAME_MESSAGES: usize = 128;
const NET_FRAME_TIME: std::time::Duration = std::time::Duration::from_millis(4);

#[derive(Clone, Copy)]
struct NetFrameBudget<'a> {
    ctx: &'a egui::Context,
    items: usize,
    messages: usize,
    deadline: std::time::Instant,
}

impl NetFrameBudget<'_> {
    fn share(self, parts: usize) -> Self {
        Self {
            items: self.items.div_ceil(parts).max(1),
            messages: self.messages.div_ceil(parts).max(1),
            ..self
        }
    }

    fn spend(&mut self, items: usize, messages: usize) {
        self.items = self.items.saturating_sub(items);
        self.messages = self.messages.saturating_sub(messages);
    }
}

#[inline]
fn pivots_digest_fast(wb: &sheetcore::Workbook) -> [u8; 32] {
    if wb.pivots.is_empty()
        && wb.pivots_removed_parts.is_empty()
        && wb.pivot_calc_fields.is_empty()
        && wb.pivot_shifts.is_empty()
    {
        static EMPTY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
        return *EMPTY.get_or_init(|| sheetcore::pivot_sync::pivots_digest(wb));
    }
    sheetcore::pivot_sync::pivots_digest(wb)
}

#[inline]
fn cell_meta_unchanged<K, V>(
    cached: &sheetcore::model::CellMetadata<K, V>,
    live: &sheetcore::model::CellMetadata<K, V>,
) -> bool {
    cached.ptr_eq(live) || (cached.is_empty() && live.is_empty())
}

#[inline]
fn axis_styles_unchanged(
    cached: &sheetcore::model::AxisStyles,
    live: &sheetcore::model::AxisStyles,
) -> bool {
    cached.ptr_eq(live) || (cached.is_empty() && live.is_empty())
}

#[inline]
fn cell_set_unchanged<T>(
    cached: &sheetcore::model::CellSet<T>,
    live: &sheetcore::model::CellSet<T>,
) -> bool {
    cached.ptr_eq(live) || (cached.is_empty() && live.is_empty())
}

fn capture_saved_sheet_inputs(sheet: &sheetcore::Sheet) -> sheetcore::Sheet {
    let mut inputs = sheet.search_snapshot();
    inputs.spilled = sheet.spilled.clone();
    inputs.cleared = sheet.cleared.clone();
    inputs.style_edits = sheet.style_edits.clone();
    inputs.notes = sheet.notes.clone();
    inputs.rich = sheet.rich.clone();
    inputs.hyperlinks = sheet.hyperlinks.clone();
    inputs
}

fn saved_sheet_core_unchanged(cached: &sheetcore::Sheet, live: &sheetcore::Sheet) -> bool {
    cached.identity == live.identity
        && cached.cell_version() == live.cell_version()
        && cached.styles.version() == live.styles.version()
        && cached.coordinate_revision() == live.coordinate_revision()
        && cached.display_style_revision() == live.display_style_revision()
        && cached.formula_revision() == live.formula_revision()
        && cell_meta_unchanged(&cached.rich_vm, &live.rich_vm)
        && cell_set_unchanged(
            cached.dynamic_formula_declarations(),
            live.dynamic_formula_declarations(),
        )
}

fn saved_sheet_meta_unchanged(cached: &sheetcore::Sheet, live: &sheetcore::Sheet) -> bool {
    cached.name == live.name
        && axis_styles_unchanged(&cached.row_styles, &live.row_styles)
        && axis_styles_unchanged(&cached.col_styles, &live.col_styles)
        && cell_set_unchanged(&cached.spilled, &live.spilled)
        && cached.cleared == live.cleared
        && cached.style_edits == live.style_edits
        && cell_meta_unchanged(&cached.notes, &live.notes)
        && cell_meta_unchanged(&cached.rich, &live.rich)
        && cell_meta_unchanged(&cached.hyperlinks, &live.hyperlinks)
}

impl net::Net {
    // Restore the session being left before processing either the verified
    // Welcome or a disconnect. Stashing must still exclude its sort operations.
    fn resume_before_intro(
        &mut self,
        uid: u64,
        session: &mut crate::doc_session::DocCollabState,
    ) -> Option<(u64, u64)> {
        let prior = self.takeover.native_intro_epoch.take()?;
        if prior.document.0 == uid {
            session.in_snapshot = prior.in_snapshot;
            session.snapshot_is_delta = prior.snapshot_is_delta;
            self.resume_sort_clocks(prior.sort_ranges);
        }
        Some(prior.document)
    }

    pub(crate) fn remember_saved_inputs(&mut self, wb: &sheetcore::Workbook) {
        *self.takeover.local_metadata.get_mut() = false;
        self.takeover.saved_settings = Some(sheetcore::cell_shift_patch::TakeoverSettings::capture(wb));
        let mut disposed: Vec<sheetcore::Sheet> = Vec::new();
        let same_topology = self.takeover.saved.len() == wb.sheets.len()
            && self
                .takeover
                .saved
                .iter()
                .zip(&wb.sheets)
                .all(|(cached, live)| cached.identity == live.identity);
        if same_topology {
            for (cached, sheet) in self.takeover.saved.iter_mut().zip(&wb.sheets) {
                if saved_sheet_core_unchanged(cached, sheet) {
                    if saved_sheet_meta_unchanged(cached, sheet) {
                        #[cfg(test)]
                        {
                            self.takeover.saved_reuses += 1;
                        }
                    } else {
                        if cached.name != sheet.name {
                            cached.name = sheet.name.clone();
                        }
                        if !axis_styles_unchanged(&cached.row_styles, &sheet.row_styles) {
                            let old = std::mem::replace(&mut cached.row_styles, sheet.row_styles.clone());
                            if old.span_count() > 1024 {
                                crate::recalc_sched::dispose_large_value(old);
                            }
                        }
                        if !axis_styles_unchanged(&cached.col_styles, &sheet.col_styles) {
                            let old = std::mem::replace(&mut cached.col_styles, sheet.col_styles.clone());
                            if old.span_count() > 1024 {
                                crate::recalc_sched::dispose_large_value(old);
                            }
                        }
                        if !cell_set_unchanged(&cached.spilled, &sheet.spilled) {
                            let old = std::mem::replace(&mut cached.spilled, sheet.spilled.clone());
                            if old.len() > 1024 {
                                crate::recalc_sched::dispose_large_value(old);
                            }
                        }
                        if cached.cleared != sheet.cleared {
                            let old = std::mem::replace(&mut cached.cleared, sheet.cleared.clone());
                            if old.len() > 1024 {
                                crate::recalc_sched::dispose_large_value(old);
                            }
                        }
                        if cached.style_edits != sheet.style_edits {
                            let old = std::mem::replace(&mut cached.style_edits, sheet.style_edits.clone());
                            if old.len() > 1024 {
                                crate::recalc_sched::dispose_large_value(old);
                            }
                        }
                        if !cell_meta_unchanged(&cached.notes, &sheet.notes) {
                            let old = std::mem::replace(&mut cached.notes, sheet.notes.clone());
                            if old.len() > 1024 {
                                crate::recalc_sched::dispose_large_value(old);
                            }
                        }
                        if !cell_meta_unchanged(&cached.rich, &sheet.rich) {
                            let old = std::mem::replace(&mut cached.rich, sheet.rich.clone());
                            if old.len() > 1024 {
                                crate::recalc_sched::dispose_large_value(old);
                            }
                        }
                        if !cell_meta_unchanged(&cached.hyperlinks, &sheet.hyperlinks) {
                            let old = std::mem::replace(&mut cached.hyperlinks, sheet.hyperlinks.clone());
                            if old.len() > 1024 {
                                crate::recalc_sched::dispose_large_value(old);
                            }
                        }
                        #[cfg(test)]
                        {
                            self.takeover.saved_meta_updates += 1;
                        }
                    }
                } else {
                    let old = std::mem::replace(cached, capture_saved_sheet_inputs(sheet));
                    disposed.push(old);
                    #[cfg(test)]
                    {
                        self.takeover.saved_rebuilds += 1;
                    }
                }
            }
        } else {
            let old_saved = std::mem::take(&mut self.takeover.saved);
            let mut old_by_id: std::collections::HashMap<u64, sheetcore::Sheet> = old_saved
                .into_iter()
                .map(|s| (s.identity, s))
                .collect();
            let mut next_saved = Vec::with_capacity(wb.sheets.len());
            for sheet in &wb.sheets {
                if let Some(mut cached) = old_by_id.remove(&sheet.identity) {
                    if saved_sheet_core_unchanged(&cached, sheet) {
                        if saved_sheet_meta_unchanged(&cached, sheet) {
                            #[cfg(test)]
                            {
                                self.takeover.saved_reuses += 1;
                            }
                        } else {
                            if cached.name != sheet.name {
                                cached.name = sheet.name.clone();
                            }
                            if !axis_styles_unchanged(&cached.row_styles, &sheet.row_styles) {
                                let old = std::mem::replace(&mut cached.row_styles, sheet.row_styles.clone());
                                if old.span_count() > 1024 {
                                    crate::recalc_sched::dispose_large_value(old);
                                }
                            }
                            if !axis_styles_unchanged(&cached.col_styles, &sheet.col_styles) {
                                let old = std::mem::replace(&mut cached.col_styles, sheet.col_styles.clone());
                                if old.span_count() > 1024 {
                                    crate::recalc_sched::dispose_large_value(old);
                                }
                            }
                            if !cell_set_unchanged(&cached.spilled, &sheet.spilled) {
                                let old = std::mem::replace(&mut cached.spilled, sheet.spilled.clone());
                                if old.len() > 1024 {
                                    crate::recalc_sched::dispose_large_value(old);
                                }
                            }
                            if cached.cleared != sheet.cleared {
                                let old = std::mem::replace(&mut cached.cleared, sheet.cleared.clone());
                                if old.len() > 1024 {
                                    crate::recalc_sched::dispose_large_value(old);
                                }
                            }
                            if cached.style_edits != sheet.style_edits {
                                let old = std::mem::replace(&mut cached.style_edits, sheet.style_edits.clone());
                                if old.len() > 1024 {
                                    crate::recalc_sched::dispose_large_value(old);
                                }
                            }
                            if !cell_meta_unchanged(&cached.notes, &sheet.notes) {
                                let old = std::mem::replace(&mut cached.notes, sheet.notes.clone());
                                if old.len() > 1024 {
                                    crate::recalc_sched::dispose_large_value(old);
                                }
                            }
                            if !cell_meta_unchanged(&cached.rich, &sheet.rich) {
                                let old = std::mem::replace(&mut cached.rich, sheet.rich.clone());
                                if old.len() > 1024 {
                                    crate::recalc_sched::dispose_large_value(old);
                                }
                            }
                            if !cell_meta_unchanged(&cached.hyperlinks, &sheet.hyperlinks) {
                                let old = std::mem::replace(&mut cached.hyperlinks, sheet.hyperlinks.clone());
                                if old.len() > 1024 {
                                    crate::recalc_sched::dispose_large_value(old);
                                }
                            }
                            #[cfg(test)]
                            {
                                self.takeover.saved_meta_updates += 1;
                            }
                        }
                        next_saved.push(cached);
                    } else {
                        disposed.push(cached);
                        next_saved.push(capture_saved_sheet_inputs(sheet));
                        #[cfg(test)]
                        {
                            self.takeover.saved_rebuilds += 1;
                        }
                    }
                } else {
                    next_saved.push(capture_saved_sheet_inputs(sheet));
                    #[cfg(test)]
                    {
                        self.takeover.saved_rebuilds += 1;
                    }
                }
            }
            disposed.extend(old_by_id.into_values());
            self.takeover.saved = next_saved;
        }
        if !disposed.is_empty() {
            crate::recalc_sched::dispose_large_value(disposed);
        }
    }

    // std::sync::mpsc has no peek. Keep the head on its original connection:
    // replacing the session invalidates it just like any other deferred event.
    fn parked_frame_ready(&mut self) -> bool {
        if self.hosting {
            self.enable_cell_shift_authority();
        }
        if self.frame_tail.is_empty() && let Ok(event) = self.events.try_recv() {
            self.frame_tail.push_back(event);
        }
        !self.frame_tail.is_empty()
    }

    fn receive_net_batch(
        &mut self,
        batch: &mut Vec<net::NetEvent>,
        budget: Option<NetFrameBudget<'_>>,
    ) -> usize {
        if self.hosting {
            self.enable_cell_shift_authority();
        }
        let mut items = 0usize;
        // Keep the one-event fairness guarantee even after another room used
        // the frame. Do not merge another large group into that last allowance.
        let one_only = budget.is_some_and(|b| std::time::Instant::now() >= b.deadline);
        while let Some(event) = self.frame_tail.pop_front().or_else(|| self.events.try_recv().ok()) {
            let cost = match &event {
                net::NetEvent::Ops(ops) => ops.len(),
                net::NetEvent::Styles { items, .. } | net::NetEvent::ConfirmedStyles(items) => items.len(),
                net::NetEvent::StylePalette { items, .. }
                | net::NetEvent::ConfirmedStylePalette { items, .. } => items.len(),
                _ => 1,
            };
            let cursor = matches!(&event, net::NetEvent::Cursor(_));
            // Allow one indivisible event even if it exceeds this room's share.
            // Subsequent events have to fit and cannot overtake a large head.
            if !batch.is_empty() && let Some(limit) = budget
                && ((one_only && !cursor) || items.saturating_add(cost) > limit.items)
            {
                self.frame_tail.push_front(event);
                limit.ctx.request_repaint();
                break;
            }
            items += cost;
            batch.push(event);
            if let Some(limit) = budget
                && ((one_only && !cursor) || items >= limit.items || batch.len() >= limit.messages)
            {
                // The remaining events stay on their original connection. They
                // cannot leak into a replacement session after disconnect.
                limit.ctx.request_repaint();
                break;
            }
        }
        items
    }
}

/// Capture lightweight Gen 9 `CellShiftOverlay` (metadata + SHA-256 manifest, zero Base64)
/// or legacy Gen 8 inline overlay off the UI thread from an O(pages) CoW `Workbook` snapshot so
/// guest joins with large pictures, ZIP part reads, or full-file `crypto::decrypt` never stall frames.
fn spawn_overlay_capture(
    wb_snap: sheetcore::model::Workbook,
    catalog: Option<crate::collab_media::HostMediaCatalog>,
    legacy_inline: bool,
    first_reply: std::sync::mpsc::Sender<sheetcore::cell_shift_patch::CellShiftOverlay>,
    extra_replies: Vec<std::sync::mpsc::Sender<sheetcore::cell_shift_patch::CellShiftOverlay>>,
) {
    let revision = catalog.as_ref().map(|c| c.snapshot_revision());
    let res = std::thread::Builder::new()
        .name("cellan-overlay-capture".into())
        .spawn(move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let overlay = if legacy_inline {
                sheetcore::cell_shift_patch::CellShiftOverlay::capture(&wb_snap)
            } else {
                net::Net::capture_host_media_overlay_with_catalog(catalog.as_ref().zip(revision), &wb_snap)
            };
            for reply in extra_replies {
                let _ = reply.send(overlay.clone());
            }
            let _ = first_reply.send(overlay);
            crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
        });
    if let Err(err) = res {
        eprintln!("[net] failed to spawn overlay capture worker: {err}");
    }
}

/// Off-UI-thread probe checking guest RAM/disk hash cache and (for disk-backed shared-drive
/// peers) verifying local ZIP part digests in a single archive open before issuing network pulls.
fn spawn_guest_media_cache_probe(
    conn_gen: u64,
    cache: crate::collab_media::GuestMediaCache,
    pending_digests: Vec<([u8; 32], u64, usize)>,
    local_pkg: Option<sheetcore::model::MediaPackageSource>,
    local_parts_to_verify: Vec<(String, [u8; 32], u64)>,
    wake_ctx: Option<egui::Context>,
) -> (
    std::sync::mpsc::Receiver<crate::collab_media::CacheProbeBatch>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let tx_bg = tx.clone();
    let fallback_digests: Vec<[u8; 32]> = pending_digests.iter().map(|(s, _, _)| *s).collect();
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    let spawned = std::thread::Builder::new()
        .name("cellan-media-probe".into())
        .spawn(move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let mut local_disk_verified_parts = Vec::new();
            let mut verified_counts: std::collections::HashMap<[u8; 32], usize> =
                std::collections::HashMap::new();
            if !cancel_bg.load(std::sync::atomic::Ordering::Acquire)
                && !local_parts_to_verify.is_empty()
                && let Some(pkg) = local_pkg
                && let Some(mut zip_src) =
                    sheetcore::pic::MediaZipSource::open_path_with_optional_password(
                        &pkg.path,
                        pkg.enc_password.as_deref(),
                    )
            {
                let part_names: Vec<&str> = local_parts_to_verify
                    .iter()
                    .map(|(p, _, _)| p.as_str())
                    .collect();
                let indexed =
                    zip_src.index_parts(part_names, sheetcore::sync::MAX_MEDIA_ASSET_BYTES);
                for (part, want_sha, want_len) in &local_parts_to_verify {
                    if let Some(d) = indexed.get(part)
                        && d.sha256 == *want_sha
                        && d.byte_len == *want_len
                    {
                        local_disk_verified_parts.push(part.clone());
                        *verified_counts.entry(*want_sha).or_insert(0) += 1;
                    }
                }
            }
            let mut hits = Vec::new();
            let mut needs_network_digests = Vec::new();
            for (sha, byte_len, target_count) in pending_digests {
                if cancel_bg.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                if verified_counts.get(&sha).copied().unwrap_or(0) >= target_count {
                    continue;
                }
                if let Some(bytes) = cache.get_verified(&sha, Some(byte_len)) {
                    hits.push((sha, bytes));
                } else {
                    needs_network_digests.push(sha);
                }
            }
            if cancel_bg.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let _ = tx_bg.send(crate::collab_media::CacheProbeBatch {
                conn_gen,
                hits,
                local_disk_verified_parts,
                needs_network_digests,
            });
            if let Some(ctx) = wake_ctx {
                ctx.request_repaint();
            }
        });
    if spawned.is_err() {
        let _ = tx.send(crate::collab_media::CacheProbeBatch {
            conn_gen,
            hits: Vec::new(),
            local_disk_verified_parts: Vec::new(),
            needs_network_digests: fallback_digests,
        });
    }
    (rx, cancel)
}

pub(crate) struct PreStructSheetCoverage {
    identity: u64,
    layout_ok: bool,
    tables_ok: bool,
    dv_ok: bool,
    cf_ok: bool,
    record_ok: bool,
    row_styles_ok: bool,
    col_styles_ok: bool,
    freeze_ok: bool,
    page_ok: bool,
    ignored_errors_ok: bool,
    charts_ok: bool,
    sparklines_ok: bool,
    pictures_ok: bool,
    textboxes_ok: bool,
    foreign_anchors_ok: bool,
    visibility_ok: bool,
    tab_color_ok: bool,
    protect_ok: bool,
    protected_ranges_ok: bool,
    scenarios_ok: bool,
    view_ok: bool,
    outline_pr_ok: bool,
    arrays_ok: bool,
}

pub(crate) struct PreStructCoverage {
    was_shared_only: bool,
    was_names_covered: bool,
    was_pivots_covered: bool,
    was_wb_protection_covered: bool,
    was_encryption_covered: bool,
    was_links_covered: bool,
    was_sources_covered: bool,
    sheets: Vec<PreStructSheetCoverage>,
}

impl SheetApp {
    pub(crate) fn capture_pre_structural_coverage(&self) -> PreStructCoverage {
        let doc_uid = self.doc_uid;
        let wb = &self.wb;
        let collab = &self.doc.collab;
        let was_names_covered = !wb.names_dirty
            || collab
                .synced_names
                .as_ref()
                .is_some_and(|(uid, names, hidden)| {
                    *uid == doc_uid && *names == wb.names && *hidden == wb.hidden_names
                });
        let was_pivots_covered = collab.shift_intro.synced_pivots_digest
            == Some(sheetcore::pivot_sync::pivots_digest(wb))
            || (!wb.pivots.iter().any(|p| p.needs_rebuild(wb))
                && wb.pivots_removed_parts.is_empty()
                && wb.pivot_calc_fields.is_empty()
                && wb.pivot_shifts.is_empty());
        let was_wb_protection_covered = !(wb.protection_dirty || wb.file_sharing_dirty)
            || collab
                .synced_wb_protection
                .as_deref()
                .is_some_and(|(uid, prot, sharing)| {
                    *uid == doc_uid
                        && *prot == wb.protection
                        && sheetcore::file_sharing::FileSharing::same_policy_opt(
                            wb.file_sharing.as_ref(),
                            sharing.as_ref(),
                        )
                });
        let was_encryption_covered = wb.encryption.as_ref().map(|e| (&e.password, e.spin))
            == wb.source_encryption.as_ref().map(|e| (&e.password, e.spin))
            || (wb.encryption.is_none() && collab.synced_open_password_cleared == Some(doc_uid));
        let was_links_covered = match collab.synced_external_links.as_ref() {
            Some((uid, links, removed)) => {
                *uid == doc_uid && *links == wb.links && *removed == wb.links_removed
            }
            None => !wb.links.iter().any(|l| l.refreshed) && !wb.links_removed,
        };
        let was_sources_covered = match collab.synced_external_sources.as_ref() {
            Some((uid, sources)) => *uid == doc_uid && *sources == wb.sources,
            None => true,
        };
        let sheets = wb
            .sheets
            .iter()
            .map(|sh| {
                let sm = collab.synced_structural_meta.get(&(doc_uid, sh.identity));
                PreStructSheetCoverage {
                    identity: sh.identity,
                    layout_ok: !sh.layout_dirty || self.sheet_layout_is_synced(sh),
                    tables_ok: self.tables_and_filter_synced(sh),
                    dv_ok: self.validations_synced(sh),
                    cf_ok: self.cf_synced(sh),
                    record_ok: (!sh.notes_dirty && !sh.rich_dirty && !sh.hyperlinks_dirty)
                        || collab
                            .synced_record_metadata
                            .get(&(doc_uid, sh.identity))
                            .is_some_and(|m| m.covers(sh)),
                    row_styles_ok: !sh.row_styles_dirty
                        || sm.is_some_and(|m| m.covers_row_styles(sh)),
                    col_styles_ok: !sh.col_styles_dirty
                        || sm.is_some_and(|m| m.covers_col_styles(sh)),
                    freeze_ok: !sh.freeze_dirty || sm.is_some_and(|m| m.covers_freeze(sh)),
                    page_ok: !sh.page_dirty || sm.is_some_and(|m| m.covers_page(sh)),
                    ignored_errors_ok: !sh.ignored_errors_dirty
                        || sm.is_some_and(|m| m.covers_ignored_errors(sh)),
                    charts_ok: !sh.charts_dirty || sm.is_some_and(|m| m.covers_charts(sh)),
                    sparklines_ok: !sh.sparklines_dirty
                        || sm.is_some_and(|m| m.covers_sparklines(sh)),
                    pictures_ok: !sh.pictures_dirty || sm.is_some_and(|m| m.covers_pictures(sh)),
                    textboxes_ok: !sh.textboxes_dirty || sm.is_some_and(|m| m.covers_textboxes(sh)),
                    foreign_anchors_ok: !sh.foreign_anchors_dirty
                        || sm.is_some_and(|m| m.covers_foreign_anchors(sh)),
                    visibility_ok: !sh.hidden_dirty
                        || sm.is_some_and(|m| m.covers_visibility(sh)),
                    tab_color_ok: !sh.tab_color_dirty
                        || sm.is_some_and(|m| m.covers_tab_color(sh)),
                    protect_ok: !sh.protect_dirty
                        || sm.is_some_and(|m| m.covers_protection(sh)),
                    protected_ranges_ok: !sh.protected_ranges_dirty
                        || sm.is_some_and(|m| m.covers_protected_ranges(sh)),
                    scenarios_ok: !sh.scenarios_dirty
                        || sm.is_some_and(|m| m.covers_scenarios(sh)),
                    view_ok: !sh.view_dirty || sm.is_some_and(|m| m.covers_sheet_view(sh)),
                    outline_pr_ok: !sh.outline_pr_dirty
                        || sm.is_some_and(|m| m.covers_outline_pr(sh)),
                    arrays_ok: sm.is_none_or(|m| m.covers_arrays(sh)),
                }
            })
            .collect();
        PreStructCoverage {
            was_shared_only: self.only_shared_cell_edits(),
            was_names_covered,
            was_pivots_covered,
            was_wb_protection_covered,
            was_encryption_covered,
            was_links_covered,
            was_sources_covered,
            sheets,
        }
    }

    pub(crate) fn record_post_structural_coverage(&mut self, pre: PreStructCoverage) {
        self.record_post_structural_coverage_impl(pre, false);
    }

    pub(crate) fn record_post_sheet_tab_coverage(&mut self, pre: PreStructCoverage) {
        self.record_post_structural_coverage_impl(pre, true);
    }

    fn record_post_structural_coverage_impl(
        &mut self,
        pre: PreStructCoverage,
        include_new_sheets: bool,
    ) {
        let doc_uid = self.doc_uid;
        if pre.was_shared_only {
            self.doc.collab.shared_cell_generation = Some((doc_uid, self.doc_gen));
        }
        if pre.was_names_covered && self.wb.names_dirty {
            self.doc.collab.synced_names = Some((
                doc_uid,
                self.wb.names.clone(),
                self.wb.hidden_names.clone(),
            ));
        }
        if pre.was_wb_protection_covered
            && (self.wb.protection_dirty || self.wb.file_sharing_dirty)
        {
            self.doc.collab.synced_wb_protection = Some(Box::new((
                doc_uid,
                self.wb.protection.clone(),
                self.wb.file_sharing.clone(),
            )));
        }
        if pre.was_encryption_covered
            && self.wb.encryption.is_none()
            && self.wb.source_encryption.is_some()
        {
            self.doc.collab.synced_open_password_cleared = Some(doc_uid);
        }
        if pre.was_links_covered
            && (self.doc.collab.synced_external_links.is_some()
                || self.wb.links.iter().any(|l| l.refreshed)
                || self.wb.links_removed)
        {
            let (links, removed) = self.wb.capture_external_links();
            self.doc.collab.synced_external_links = Some((doc_uid, links, removed));
        }
        if pre.was_sources_covered && self.doc.collab.synced_external_sources.is_some() {
            self.doc.collab.synced_external_sources =
                Some((doc_uid, self.wb.capture_external_sources()));
        }
        if pre.was_pivots_covered {
            let pd = sheetcore::pivot_sync::pivots_digest(&self.wb);
            self.doc.collab.shift_intro.synced_pivots_digest = Some(pd);
            self.doc.collab.shift_intro.last_known_pivots_digest = Some(pd);
        }
        for si in 0..self.wb.sheets.len() {
            let id = self.wb.sheets[si].identity;
            let fallback_new = PreStructSheetCoverage {
                identity: id,
                layout_ok: true,
                tables_ok: true,
                dv_ok: true,
                cf_ok: true,
                record_ok: true,
                row_styles_ok: true,
                col_styles_ok: true,
                freeze_ok: true,
                page_ok: true,
                ignored_errors_ok: true,
                charts_ok: true,
                sparklines_ok: true,
                pictures_ok: true,
                textboxes_ok: true,
                foreign_anchors_ok: true,
                visibility_ok: true,
                tab_color_ok: true,
                protect_ok: true,
                protected_ranges_ok: true,
                scenarios_ok: true,
                view_ok: true,
                outline_pr_ok: true,
                arrays_ok: true,
            };
            let pre_sh = match pre.sheets.iter().find(|s| s.identity == id) {
                Some(found) => found,
                None if include_new_sheets => &fallback_new,
                None => continue,
            };
            if pre_sh.layout_ok && self.wb.sheets[si].layout_dirty {
                self.mark_sheet_layout_synced(si, true);
            }
            let sh = &self.wb.sheets[si];
            let key = (doc_uid, id);
            if pre_sh.tables_ok && (sh.tables_dirty || sh.filter_dirty) {
                self.doc
                    .collab
                    .synced_tables
                    .insert(key, (sh.tables.clone(), sh.filter.clone(), sh.hidden_rows.clone()));
            }
            if pre_sh.dv_ok && sh.dv_dirty {
                self.doc.collab.synced_validations.insert(key, sh.dv.clone());
            }
            if pre_sh.cf_ok && sh.cf_dirty {
                self.doc.collab.synced_cf.insert(key, sh.cf.clone());
            }
            if pre_sh.record_ok && (sh.notes_dirty || sh.rich_dirty || sh.hyperlinks_dirty) {
                self.doc
                    .collab
                    .synced_record_metadata
                    .insert(key, crate::data_reorder::SharedRecordMetadata::capture(sh));
            }
            let need_sm = (pre_sh.row_styles_ok && sh.row_styles_dirty)
                || (pre_sh.col_styles_ok && sh.col_styles_dirty)
                || (pre_sh.freeze_ok && sh.freeze_dirty)
                || (pre_sh.page_ok && sh.page_dirty)
                || (pre_sh.ignored_errors_ok && sh.ignored_errors_dirty)
                || (pre_sh.charts_ok && sh.charts_dirty)
                || (pre_sh.sparklines_ok && sh.sparklines_dirty)
                || (pre_sh.pictures_ok && sh.pictures_dirty)
                || (pre_sh.textboxes_ok && sh.textboxes_dirty)
                || (pre_sh.foreign_anchors_ok && sh.foreign_anchors_dirty)
                || (pre_sh.visibility_ok && sh.hidden_dirty)
                || (pre_sh.tab_color_ok && sh.tab_color_dirty)
                || (pre_sh.protect_ok && sh.protect_dirty)
                || (pre_sh.protected_ranges_ok && sh.protected_ranges_dirty)
                || (pre_sh.scenarios_ok && sh.scenarios_dirty)
                || (pre_sh.view_ok && sh.view_dirty)
                || (pre_sh.outline_pr_ok && sh.outline_pr_dirty)
                || (pre_sh.arrays_ok
                    && (self
                        .doc
                        .collab
                        .synced_structural_meta
                        .get(&key)
                        .is_some_and(|m| m.arrays.is_some())
                        || !sh.arrays.is_empty()));
            if need_sm {
                let entry = self
                    .doc
                    .collab
                    .synced_structural_meta
                    .entry(key)
                    .or_default();
                if pre_sh.row_styles_ok && sh.row_styles_dirty {
                    entry.row_styles = Some(sh.row_styles.clone());
                }
                if pre_sh.col_styles_ok && sh.col_styles_dirty {
                    entry.col_styles = Some(sh.col_styles.clone());
                }
                if pre_sh.freeze_ok && sh.freeze_dirty {
                    entry.freeze = Some(sh.freeze);
                }
                if pre_sh.page_ok && sh.page_dirty {
                    entry.page = Some(sh.page.clone());
                }
                if pre_sh.ignored_errors_ok && sh.ignored_errors_dirty {
                    entry.ignored_errors = Some(sh.ignored_errors.clone());
                }
                if pre_sh.charts_ok && sh.charts_dirty {
                    entry.charts = Some(sh.charts.clone());
                }
                if pre_sh.sparklines_ok && sh.sparklines_dirty {
                    entry.sparklines = Some(sh.sparklines.clone());
                }
                if pre_sh.pictures_ok && sh.pictures_dirty {
                    entry.pictures = Some(sh.pictures.clone());
                }
                if pre_sh.textboxes_ok && sh.textboxes_dirty {
                    entry.textboxes = Some(sh.textboxes.clone());
                }
                if pre_sh.foreign_anchors_ok && sh.foreign_anchors_dirty {
                    entry.foreign_anchors = Some(sh.foreign_anchors.clone());
                }
                if pre_sh.visibility_ok && sh.hidden_dirty {
                    entry.visibility = Some(sh.visibility());
                }
                if pre_sh.tab_color_ok && sh.tab_color_dirty {
                    entry.tab_color = Some(sh.tab_color);
                }
                if pre_sh.protect_ok && sh.protect_dirty {
                    entry.protection = Some(sh.protection.clone());
                }
                if pre_sh.protected_ranges_ok && sh.protected_ranges_dirty {
                    entry.protected_ranges = Some(sh.protected_ranges.clone());
                }
                if pre_sh.scenarios_ok && sh.scenarios_dirty {
                    entry.scenarios = Some(sheetcore::sync::ScenarioState::capture(sh));
                }
                if pre_sh.view_ok && sh.view_dirty {
                    entry.sheet_view = Some((sh.show_gridlines, sh.show_headings));
                }
                if pre_sh.outline_pr_ok && sh.outline_pr_dirty {
                    entry.outline_pr = Some((
                        sh.outline_summary_below,
                        sh.outline_summary_right,
                        sh.outline_symbols,
                    ));
                }
                if pre_sh.arrays_ok && (entry.arrays.is_some() || !sh.arrays.is_empty()) {
                    entry.arrays = Some(sh.arrays.clone());
                }
            }
        }
    }

    /// 与指定后台 `DocSession` 交换 9 个冻结 `DocCore` 投影字段及 `DocState`（零 `wb_epoch` / 缓存 / AI 挂载变动）。
    fn swap_active_doc_with_parked(&mut self, parked: &mut DocSession) {
        let SheetApp {
            wb,
            undo,
            sheet_idx,
            sel,
            sel_end,
            doc_gen,
            doc_uid,
            tasks,
            net,
            doc,
            ..
        } = self;
        let doc_session::DocCore {
            wb: p_wb,
            undo: p_undo,
            sheet_idx: p_sheet_idx,
            sel: p_sel,
            sel_end: p_sel_end,
            doc_gen: p_doc_gen,
            doc_uid: p_doc_uid,
            tasks: p_tasks,
            net: p_net,
        } = &mut parked.core;
        std::mem::swap(wb, p_wb);
        std::mem::swap(undo, p_undo);
        std::mem::swap(sheet_idx, p_sheet_idx);
        std::mem::swap(sel, p_sel);
        std::mem::swap(sel_end, p_sel_end);
        std::mem::swap(doc_gen, p_doc_gen);
        std::mem::swap(doc_uid, p_doc_uid);
        std::mem::swap(tasks, p_tasks);
        std::mem::swap(net, p_net);
        std::mem::swap(doc, &mut parked.state);
    }

    /// 在不打断活动标签编辑态、不改 `wb_epoch`、不污染活动标签缓存/状态栏/弹窗/AI 挂载的前提下，
    /// 对单个后台挂起标签页（`TabSlot::Parked`）执行协作事件轮询或无感顺延处理。
    pub(crate) fn with_parked_doc_shielded<R>(
        &mut self,
        idx: usize,
        f: impl FnOnce(&mut Self) -> R,
    ) -> Option<R> {
        if idx >= self.workspace.tabs.len()
            || idx == self.workspace.active_tab
            || !matches!(self.workspace.tabs[idx], TabSlot::Parked(_))
        {
            return None;
        }
        let TabSlot::Parked(mut target_doc) =
            std::mem::replace(&mut self.workspace.tabs[idx], TabSlot::Active)
        else {
            return None;
        };

        // 暂存所有属于活动标签的前台 UI 瞬态，确保后台协作处理零串扰
        let saved_editing = self.editing.take();
        let saved_edit_doc_uid = self.editor.edit_doc_uid.take();
        let saved_edit_sheet = self.editor.edit_sheet.take();
        let saved_edit_sel = self.editor.edit_sel.take();
        let saved_dv_alert = self.editor.dv_alert.take();
        let saved_status = std::mem::take(&mut self.status);
        let saved_status_level = self.app.status_level;
        let saved_status_explicit = self.app.status_explicit_text.take();
        let saved_status_history_len = self.app.status_history.len();
        let saved_members_open = self.dialogs.collab_chart_app.members_open;
        let saved_members_join_error = self.dialogs.collab_chart_app.members_join_error.take();
        let saved_join_addr = std::mem::take(&mut self.dialogs.collab_chart_app.join_addr);
        let saved_bg_paste = self.clipboard.bg_paste.take();
        let saved_cf_stats_gen = self.caches.cf_stats_gen;
        let saved_invalid_gen = self.caches.invalid_gen;
        let saved_pivot_field_settings = self.pivot_ui.field_settings.take();
        let saved_pivot_grid_filter = self.pivot_ui.grid_filter.take();
        let saved_pivot_change_source = self.pivot_ui.change_source.take();
        let saved_pivot_options_id = self.pivot_ui.options_pivot_id.take();
        let saved_pivot_options_draft = self.pivot_ui.options_draft.take();
        let saved_nav_rect = self.interaction.nav_rect.take();
        let saved_dv_open = self.interaction.dv_open.take();
        let saved_wb_epoch = self.workspace.wb_epoch;
        let prev_polling = self.workspace.polling_parked_collab;

        self.swap_active_doc_with_parked(&mut target_doc);
        // 把原活动文档临时放入 tabs[idx]，保证 other_document_paths 等全标签扫描完整可见所有工作簿
        self.workspace.tabs[idx] = TabSlot::Parked(target_doc);
        self.workspace.polling_parked_collab = true;

        let result = f(self);

        self.workspace.polling_parked_collab = prev_polling;
        self.workspace.wb_epoch = saved_wb_epoch;
        if let TabSlot::Parked(mut orig_active) =
            std::mem::replace(&mut self.workspace.tabs[idx], TabSlot::Active)
        {
            self.swap_active_doc_with_parked(&mut orig_active);
            self.workspace.tabs[idx] = TabSlot::Parked(orig_active);
        }

        self.editing = saved_editing;
        self.editor.edit_doc_uid = saved_edit_doc_uid;
        self.editor.edit_sheet = saved_edit_sheet;
        self.editor.edit_sel = saved_edit_sel;
        self.editor.dv_alert = saved_dv_alert;
        self.status = saved_status;
        self.app.status_level = saved_status_level;
        self.app.status_explicit_text = saved_status_explicit;
        self.app.status_history.truncate(saved_status_history_len);
        self.dialogs.collab_chart_app.members_open = saved_members_open;
        self.dialogs.collab_chart_app.members_join_error = saved_members_join_error;
        self.dialogs.collab_chart_app.join_addr = saved_join_addr;
        self.clipboard.bg_paste = saved_bg_paste;
        self.caches.cf_stats_gen = saved_cf_stats_gen;
        self.caches.invalid_gen = saved_invalid_gen;
        self.pivot_ui.field_settings = saved_pivot_field_settings;
        self.pivot_ui.grid_filter = saved_pivot_grid_filter;
        self.pivot_ui.change_source = saved_pivot_change_source;
        self.pivot_ui.options_pivot_id = saved_pivot_options_id;
        self.pivot_ui.options_draft = saved_pivot_options_draft;
        self.interaction.nav_rect = saved_nav_rect;
        self.interaction.dv_open = saved_dv_open;

        Some(result)
    }

    /// The foreground gets half under contention, all when parked rooms are idle.
    /// Every backlogged room still gets at least one whole event per pass.
    pub(crate) fn poll_net_frame(&mut self, ctx: &egui::Context) {
        self.poll_net_frame_until(ctx, std::time::Instant::now() + NET_FRAME_TIME);
    }

    /// Refresh lightweight O(sheets) overlay fingerprints on the active and parked hosting
    /// tabs so local host metadata/style/chart/CF/merge/pivot/spill changes immediately
    /// invalidate cached `PreparedOverlayIntro` while idle frames do zero workbook hashing.
    pub(crate) fn sync_host_overlay_fingerprints(&mut self) {
        if let Some(net) = self.net.as_ref()
            && net.hosting
        {
            net.sync_app_overlay_state_stamped(
                &self.wb,
                self.doc_gen,
                self.workspace.wb_epoch,
                self.doc.calc.manual_calc,
            );
            if !self.wb.dirty && self.tasks.saving.is_none() {
                let clock = self.doc.collab.peer.as_ref().map_or(u64::MAX, |p| p.clock);
                net.compact_host_shadow_grids_after_save(&self.wb, clock);
            }
        }
        for tab in &self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab
                && let Some(net) = doc.core.net.as_ref()
                && net.hosting
            {
                net.sync_app_overlay_state_stamped(
                    &doc.core.wb,
                    doc.core.doc_gen,
                    0,
                    doc.state.calc.manual_calc,
                );
                if !doc.core.wb.dirty && doc.core.tasks.saving.is_none() {
                    let clock = doc.state.collab.peer.as_ref().map_or(u64::MAX, |p| p.clock);
                    net.compact_host_shadow_grids_after_save(&doc.core.wb, clock);
                }
            }
        }
    }

    fn poll_net_frame_until(&mut self, ctx: &egui::Context, deadline: std::time::Instant) {
        self.poll_pending_join_probe();
        let mut parked = 0;
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab
                && doc.core.net.as_mut().is_some_and(net::Net::parked_frame_ready)
            {
                parked += 1;
            }
        }
        let mut remaining = NetFrameBudget {
            ctx, deadline, items: NET_FRAME_ITEMS, messages: NET_FRAME_MESSAGES,
        };
        let budget = remaining.share(if parked == 0 { 1 } else { 2 });
        if let Some(net) = self.net.as_mut() {
            let batch = &mut self.doc.collab.pending_bg_net_events;
            let items = net.receive_net_batch(batch, Some(budget));
            remaining.spend(items, batch.len());
        }
        if self.doc.collab.pending_bg_net_events.is_empty() {
            self.answer_deferred_save_requests(Some(ctx));
            self.poll_guest_media(Some(ctx));
            self.poll_queued_paste();
        } else {
            self.dispatch_prefetched(Some(budget));
        }
        self.poll_parked_collab_tabs(Some((remaining, parked)));
    }

    fn poll_parked_collab_tabs(&mut self, mut frame: Option<(NetFrameBudget<'_>, usize)>) {
        let tab_count = self.workspace.tabs.len();
        let parked = tab_count.saturating_sub(1);
        // Rotate the first chance at spare time. Explicit drains retain tab order.
        let start = match frame {
            Some((b, count)) if count > 1 && parked > 1 => b.ctx.cumulative_pass_nr() as usize % parked,
            _ => 0,
        };
        for offset in 0..parked {
            let pos = (start + offset) % parked;
            let idx = pos + usize::from(pos >= self.workspace.active_tab);
            let budget = frame.map(|(left, count)| left.share(count.max(1)));
            let (has_events, has_calc, has_media, has_save, leaving) = match &mut self.workspace.tabs[idx] {
                TabSlot::Parked(doc) => {
                    // Each idle connection was already checked once above. New
                    // arrivals use the regular network wakeup for the next pass.
                    if let Some(n) = doc.core.net.as_mut()
                        && (frame.is_none() || !n.frame_tail.is_empty())
                    {
                        let batch = &mut doc.state.collab.pending_bg_net_events;
                        let items = n.receive_net_batch(batch, budget);
                        if let Some((left, waiting)) = &mut frame {
                            left.spend(items, batch.len());
                            *waiting = waiting.saturating_sub(1);
                        }
                    }
                    let calc = &doc.state.calc;
                    let pending = doc.core.net.is_some() && budget.is_some()
                        && !doc.state.collab.in_snapshot
                        && (calc.bg_deps_rx.is_some() || calc.bg_recalc_rx.is_some()
                            || (!calc.manual_calc && !doc.core.wb.calc_manual
                                && doc.core.tasks.has_pending_calculation(false)));
                    let media_active =
                        doc.core.net.is_some() && doc.state.collab.media.has_pending();
                    (
                        !doc.state.collab.pending_bg_net_events.is_empty(),
                        pending,
                        media_active,
                        !doc.core.tasks.deferred_save_requests.is_empty(),
                        doc.state.collab.leave_when_saved && doc.core.tasks.saving.is_none(),
                    )
                }
                TabSlot::Active => (false, false, false, false, false),
            };
            if leaving {
                // The user stopped sharing here before switching tabs, and its save is written.
                let _ = self.with_parked_doc_shielded(idx, |app| app.leave_session());
                continue;
            }
            if has_events || has_calc || has_media || has_save {
                let _ = self.with_parked_doc_shielded(idx, |app| {
                    if has_events {
                        app.dispatch_prefetched(budget);
                        app.sync_history();
                    } else {
                        if has_save {
                            app.answer_deferred_save_requests(budget.map(|b| b.ctx));
                        }
                        if has_media {
                            app.poll_guest_media(budget.map(|b| b.ctx));
                        }
                    }
                    // A quiet room must also progress after the final incoming
                    // edit exhausted its frame. Never evaluate a partial join.
                    if let Some(b) = budget && app.net.is_some() && !app.doc.collab.in_snapshot {
                        app.poll_silent_recalc();
                        app.start_silent_recalc(b.ctx);
                    }
                });
            }
        }
        self.drain_completed_transfer_moves();
    }

    /// Submit a cross-workbook `SheetTabOp::Insert` into a collaborating parked tab without
    /// mutating the target workbook before host confirmation; stores `pending_move` on the
    /// target tab's `DocCollabState` so source sheet deletion on Move only happens after confirm.
    pub(crate) fn submit_parked_tab_sheet_transfer(
        &mut self,
        target_doc: usize,
        patch: sheetcore::tx::SheetTabPatch,
        pending: crate::doc_session::PendingCrossTabSheetMove,
    ) -> Result<(), String> {
        let Some(res) = self.with_parked_doc_shielded(target_doc, |app| {
            let label = patch.label().to_owned();
            let tx_id = app.submit_room_sheet_tab_ops_tracked(patch.ops, Some(&label))?;
            let mut tracked = pending;
            tracked.tx_id = tx_id;
            app.doc.collab.pending_transfer_move = Some(tracked);
            Ok(())
        }) else {
            return Err("目标工作簿标签页已不可用".into());
        };
        res
    }

    /// Reconcile any confirmed or rejected cross-tab sheet transfers across active & parked tabs.
    pub(crate) fn drain_completed_transfer_moves(&mut self) {
        if self.workspace.polling_parked_collab {
            return;
        }
        let mut completed = Vec::new();
        let mut rejected = Vec::new();
        if let Some(done) = self.doc.collab.completed_transfer_move.take() {
            completed.push(done);
        }
        if let Some(rej) = self.doc.collab.transfer_move_rejected.take() {
            rejected.push(rej);
        }
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                if let Some(done) = doc.state.collab.completed_transfer_move.take() {
                    completed.push(done);
                }
                if let Some(rej) = doc.state.collab.transfer_move_rejected.take() {
                    rejected.push(rej);
                }
            }
        }
        for (action_label, reason) in rejected {
            self.set_status_warn(format!("{action_label}失败：{reason}（原工作表已保留）"));
        }
        for done in completed {
            let verb = if done.copy { "复制" } else { "移动" };
            if !done.copy {
                // The other book accepted the previous snapshot. A newly
                // opened editor still belongs to the user, not this receipt.
                let clear_source = |app: &mut Self| {
                    if app.doc_uid != done.src_doc_uid
                        || app.doc_gen != done.src_doc_gen
                        || app.wb.sheets.len() < 2
                        || app.net.as_ref().is_some_and(|n| n.pending_structure())
                    {
                        return false;
                    }
                    let Some(pos) = app.wb.sheets.iter().position(|s| {
                        s.identity == done.src_sheet_identity && *s.cell_version() == done.src_cells
                    }) else {
                        return false;
                    };
                    let before = app.wb.sheets.len();
                    crate::structural_ops::delete_sheet_immediate(app, pos);
                    app.wb.sheets.len() < before
                        || app.net.as_ref().is_some_and(|n| n.pending_structure())
                };
                let submitted = if self.doc_uid == done.src_doc_uid {
                    !crate::doc_io::tabs::foreground_input_pending(self) && clear_source(self)
                } else if self.editor.edit_doc_uid != Some(done.src_doc_uid)
                    && let Some(src_tab) = self.workspace.tabs.iter().position(|t| {
                        matches!(t, TabSlot::Parked(d) if d.core.doc_uid == done.src_doc_uid)
                    })
                {
                    self.with_parked_doc_shielded(src_tab, clear_source).unwrap_or(false)
                } else {
                    false
                };
                if !submitted {
                    self.set_status_warn(format!(
                        "已将「{}」复制到「{}」。源工作簿已变化或当前无法移出，未继续删除原表，请核对两份内容",
                        done.placed_name, done.dst_title
                    ));
                    continue;
                }
            }
            self.set_status_info(format!(
                "已将「{}」{verb}到「{}」",
                done.placed_name, done.dst_title
            ));
        }
    }

    fn dispatch_prefetched(&mut self, budget: Option<NetFrameBudget<'_>>) {
        self.doc.collab.pending_dispatch = budget.map(|b| (b.ctx.clone(), b.deadline));
        self.poll_net();
    }

    /// A probe authorizes connecting, not replacing the sheet. The user can
    /// still edit before Welcome or between Welcome and the last intro chunk.
    fn guard_member_intro(&mut self, connection: Option<u64>, event: &mut net::NetEvent) {
        use net::NetEvent;
        let Some(join) = self.tasks.member_join.as_ref() else { return };
        let JoinStep::Connecting(id) = join.step else { return };
        if connection != Some(id) || matches!(event, NetEvent::Denied(_)
            | NetEvent::HostClosing { .. } | NetEvent::Disconnected(_))
        {
            self.tasks.member_join = None;
            return;
        }
        let (wrong_room, done) = match event {
            NetEvent::Welcome { room_id, .. } => (
                join.expected_room.as_ref().is_some_and(|expected| expected != room_id.as_str()), false,
            ),
            NetEvent::SnapshotDone | NetEvent::PreparedSnapshotDone(_) | NetEvent::DeltaSnapshotDone(_) =>
                (false, true),
            _ => return,
        };
        if wrong_room || !self.member_join_current(join) {
            self.tasks.member_join = None;
            if let Some(n) = self.net.as_mut() {
                n.takeover.intro.clear();
                n.resume_before_intro(self.doc_uid, &mut self.doc.collab);
            }
            *event = NetEvent::Denied("文档、编辑状态或主持会话已变化，已保留本地内容。请重新确认。".into());
        } else if done {
            // From this point through snapshot replay there is no frame boundary.
            self.tasks.member_join = None;
        }
    }

    // A replacement connection cannot acknowledge the old host's save request.
    fn interrupt_delegated_save(&mut self) {
        if let Some((uid, _)) = self.doc.collab.delegated_save_pending.take() {
            if uid == self.doc_uid && (self.wb.path.is_none() || self.is_shared_client_source()) {
                self.tasks.autosave_after_detach = Some(false);
            } else if uid == self.doc_uid {
                self.doc.load.push_notice(doc_io::save::unconfirmed_original_notice(
                    uid,
                    crate::i18n::pick("协作连接已中断。重连后可按 Ctrl+S 再次保存。", "Disconnected. Reconnect and press Ctrl+S to save again.").into(),
                ));
            }
            if self.closing_document(uid) {
                self.pause_close(uid, Some("与协作主持人的连接中断，尚未确认保存。请重试或另存副本。".into()));
            }
        }
    }

    fn suspend_joined_guest(&mut self) {
        if let Some(n) = self.net.as_mut().filter(|n| !n.hosting)
            && self.doc.collab.joined_doc
        {
            if !n.takeover.replacing_connection {
                n.takeover.reconnecting_guest = Some((self.doc_uid, self.doc.collab.room_lost));
            }
            self.doc.collab.joined_doc = false;
        }
    }

    // Cross the session boundary as soon as Welcome arrives. The old workbook,
    // address epoch and outbox must remain intact until the image source is verified.
    fn begin_snapshot_reception(&mut self, delta_sync: bool) {
        self.interrupt_delegated_save();
        self.doc.collab.room_lost = false;
        self.doc.collab.joined_doc = false;
        self.tasks.cancel_manual_recalc();
        self.doc.collab.in_snapshot = true;
        self.doc.collab.snapshot_is_delta = delta_sync;
        self.doc.collab.collab_ui_cache = None;
    }

    pub(crate) fn poll_net(&mut self) {
        use net::NetEvent;
        self.poll_pending_join_probe();
        let dispatch = self.doc.collab.pending_dispatch.take();
        let budget = dispatch.as_ref();
        // Standalone headless `poll_net()` callers do not go through `eframe::App::update`;
        // sync the active host fingerprint once here (real UI frames sync once at frame end).
        if budget.is_none()
            && let Some(net) = self.net.as_ref()
            && net.hosting
        {
            net.sync_app_overlay_state_stamped(
                &self.wb,
                self.doc_gen,
                self.workspace.wb_epoch,
                self.doc.calc.manual_calc,
            );
            if !self.wb.dirty && self.tasks.saving.is_none() {
                let clock = self.doc.collab.peer.as_ref().map_or(u64::MAX, |p| p.clock);
                net.compact_host_shadow_grids_after_save(&self.wb, clock);
            }
        }
        // Sample the guest acknowledgement *before* checking for queued commits. A copy
        // already in transit may still need the winners preceding a locally queued edit.
        let settled_guest = self.net.as_ref().filter(|n| !n.hosting).map(|n| n.acked_op_ts());
        let mut raw_events = std::mem::take(&mut self.doc.collab.pending_bg_net_events);
        // UI and parked-tab callers pass a complete, pre-fetched batch. Direct
        // callers (notably the background paste coordinate guard) need a full
        // drain so an already queued structural change cannot be overtaken.
        let prefetched = !raw_events.is_empty();
        if !prefetched && let Some(n) = self.net.as_mut() {
            n.receive_net_batch(&mut raw_events, None);
        }
        if raw_events.is_empty() {
            let tracking = &mut self.doc.collab.shift_intro;
            tracking.checked_copies.retain(|(key, ..)| key.strong_count() != 0);
            let settled = settled_guest
                .or_else(|| tracking.checked_copies.iter().map(|(_, _, clock)| *clock).min())
                .unwrap_or(u64::MAX);
            // Bound the UI cost of releasing a large provisional paste.
            for _ in 0..4096 {
                if !tracking.before_local_cells.first_key_value().is_some_and(|(ts, _)| *ts <= settled) {
                    break;
                }
                tracking.before_local_cells.pop_first();
            }
            self.answer_deferred_save_requests(budget.map(|(ctx, _)| ctx));
            self.poll_guest_media(budget.map(|(ctx, _)| ctx));
            if !self.workspace.polling_parked_collab {
                self.poll_queued_paste();
                self.poll_parked_collab_tabs(None);
            }
            return;
        }
        // 合并同一轮通道中连续的实时 Ops / Styles / ConfirmedStyles 分片，
        // 使 10 万格粘贴/刷格式一次性落表并触发单次后台批量重算，根治 196×12ms 主线程重算风暴！
        let mut events: Vec<net::NetEvent> = Vec::with_capacity(raw_events.len());
        for ev in raw_events {
            match (events.last_mut(), ev) {
                (Some(net::NetEvent::Ops(prev)), net::NetEvent::Ops(more)) => {
                    prev.extend(more);
                }
                (
                    Some(net::NetEvent::Styles {
                        site: s1,
                        items: prev,
                        snapshot: snap1,
                    }),
                    net::NetEvent::Styles {
                        site: s2,
                        items: more,
                        snapshot: snap2,
                    },
                ) if *snap1 == snap2 && (*snap1 || *s1 == s2) => {
                    prev.extend(more);
                }
                (
                    Some(net::NetEvent::ConfirmedStyles(prev)),
                    net::NetEvent::ConfirmedStyles(more),
                ) => {
                    prev.extend(more);
                }
                (
                    Some(net::NetEvent::AuditSync {
                        doc_id: prev_doc,
                        head_seq: prev_seq,
                        payload_b64: prev_payload,
                    }),
                    net::NetEvent::AuditSync {
                        doc_id,
                        head_seq,
                        payload_b64,
                    },
                ) if !doc_id.is_empty() && head_seq > 0 => {
                    *prev_doc = doc_id;
                    *prev_seq = head_seq;
                    *prev_payload = payload_b64;
                }
                (_, other) => events.push(other),
            }
        }
        let connection = self.net.as_ref().map(|n| n.handle_id());
        let mut events_iter = events.into_iter().peekable();
        let mut first = true;
        let mut replaying_intro = false;
        let mut seen_gen = self.doc_gen;
        let mut merged_result_changed = false;
        while let Some(mut e) = events_iter.next() {
            if merged_result_changed && !matches!(&e, net::NetEvent::Merge { .. }) {
                crate::recalc_sched::queue_merge_refresh(self);
                merged_result_changed = false;
            }
            self.keep_queued_coverage(&mut seen_gen);
            if !first && self.net.as_ref().map(|n| n.handle_id()) != connection {
                break;
            }
            if !first && !replaying_intro && let Some((ctx, deadline)) = budget {
                if std::time::Instant::now() >= *deadline && let Some(n) = self.net.as_mut() {
                    for remaining in events_iter.rev() {
                        n.frame_tail.push_front(remaining);
                    }
                    n.frame_tail.push_front(e);
                    ctx.request_repaint();
                    break;
                }
            }
            first = false;
            let member_intro = self.tasks.member_join.as_ref().is_some_and(|join|
                matches!(join.step, JoinStep::Connecting(id) if Some(id) == connection));
            if !replaying_intro && self.tasks.member_join.is_some() {
                self.guard_member_intro(connection, &mut e);
            }
            // 首次加入时文件已打开，Welcome 清表后若断线会留下空表或部分远端数据。
            // 接任者还可能缺少旧主持人已收件但未落盘的修改。两者都只暂存这次握手，
            // 完整收齐后再执行 Welcome。暂存绑定原连接，跨帧继续使用同一收取预算。
            // Refuse before the host snapshot or any outbox replay can reinterpret
            // guest coordinates. The offline copy already holds every user edit.
            if matches!(e, NetEvent::Welcome { .. })
                && self.net.as_ref().is_some_and(|n| !n.hosting && !n.supports_pivot_sync())
                && self.offline_pivot_requires_sheet_sync()
            {
                e = NetEvent::Denied(net::UNCONFIRMED_PIVOT_ORDER.into());
            }
            let first_file_join = (self.doc.collab.shift_intro.room_id.is_empty() || member_intro)
                && self.wb.path.is_some() && !self.wb.dirty;
            // A verified reconnect on the same socket endpoint can replace
            // remote-only changes. A new connection has no prior peer clock,
            // so always check its full snapshot when the workbook is dirty.
            let verify_takeover = matches!(&e, NetEvent::Welcome { room_id, .. }
                if !self.doc.collab.shift_intro.room_id.is_empty()
                    && self.wb.dirty && self.is_shared_client_source()
                    && self.net.as_ref().is_some_and(|n| n.takeover.replacing_connection
                        || (*room_id != self.doc.collab.shift_intro.room_id
                            && (n.takeover.local_metadata.load(std::sync::atomic::Ordering::Acquire)
                                || self.undo.can_undo() || self.undo.can_redo()
                                || self.doc.collab.rejoin_outbox.is_some()
                                || !self.doc.collab.outbox.is_empty()
                                || self.doc.collab.peer.as_ref().is_some_and(|p| {
                                    p.cells.values().any(|op| op.site == p.site && op.ts > 1)
                                })))));
            use sheetcore::cell_shift_patch::CellShiftOverlay as Overlay;
            // Reuse the takeover staging queue. A full snapshot may contain images even
            // if this window is blank. Old deltas can never establish a local binding.
            let stage_for_native = matches!(e, NetEvent::Welcome { .. })
                && self.net.as_ref().is_some_and(|n| !n.hosting &&
                    (Overlay::needs_native_state(&self.wb)
                        || (matches!(e, NetEvent::Welcome { delta_sync: false, .. })
                            && n.supports_native_shift())
                        // The same-room delta must not bypass the local-file guard.
                        || !self.wb.external_pivots.is_empty()
                        || Overlay::needs_extended_layout(&self.wb)
                        || Overlay::needs_filter_time(&self.wb)));
            let current_epoch = (self.doc_uid, self.doc_gen);
            if stage_for_native && !verify_takeover && !first_file_join
                && self.net.as_ref().is_some_and(|n| n.takeover.intro.is_empty())
                && let NetEvent::Welcome { room_id, delta_sync, .. } = &e
            {
                let same_room = !room_id.is_empty() && self.current_outbox_coord().room_id == *room_id;
                if let Some(net) = self.net.as_mut() {
                    let prior = &self.doc.collab;
                    net.takeover.native_intro_epoch = Some(net::NativeIntroEpoch {
                        document: current_epoch,
                        in_snapshot: prior.in_snapshot,
                        snapshot_is_delta: prior.snapshot_is_delta,
                        sort_ranges: if same_room && *delta_sync {
                            Vec::new()
                        } else {
                            net.pause_sort_clocks()
                        },
                    });
                }
                self.suspend_joined_guest();
                self.begin_snapshot_reception(*delta_sync);
            }
            if let Some(n) = self.net.as_mut()
                && (stage_for_native || verify_takeover || !n.takeover.intro.is_empty()
                    || (first_file_join && !n.hosting && matches!(e, NetEvent::Welcome { .. })))
            {
                // Only the same room can resume the old guest. A successor even
                // on the same address must go through the takeover/retry path.
                if n.takeover.intro.is_empty()
                    && let NetEvent::Welcome { room_id, .. } = &e
                    && (verify_takeover || first_file_join || room_id.is_empty()
                        || *room_id != self.doc.collab.shift_intro.room_id)
                {
                    n.takeover.reconnecting_guest = None;
                }
                // 增量快照的后台构建器可在收取期间请求当前基线，回复不修改工作簿。
                if let NetEvent::CaptureDeltaBase(reply) = &e
                    && matches!(n.takeover.intro.first(), Some(NetEvent::Welcome { delta_sync: true, .. }))
                {
                    let _ = reply.send(sheetcore::sync::DeltaBase::capture(&self.wb));
                    continue;
                }
                let complete = matches!(e, NetEvent::SnapshotDone
                    | NetEvent::PreparedSnapshotDone(_) | NetEvent::DeltaSnapshotDone(_));
                let failed = matches!(e, NetEvent::Disconnected(_) | NetEvent::HostClosing { .. }
                    | NetEvent::Denied(_));
                let aborted = failed || (!n.takeover.intro.is_empty() && matches!(e, NetEvent::Welcome { .. }));
                n.takeover.intro.push(e);
                if !complete && !aborted {
                    continue;
                }
                let mut pending = std::mem::take(&mut n.takeover.intro);
                let staged_only = n.resume_before_intro(self.doc_uid, &mut self.doc.collab);
                let incoming = match pending.last() {
                    Some(NetEvent::PreparedSnapshotDone(s)) => Some(s.sheets.as_slice()),
                    _ => None,
                };
                let images_ok = pending
                    .iter()
                    .rev()
                    .find_map(|ev| match ev {
                        NetEvent::CellShiftOverlay { overlay, .. } => Some(overlay),
                        _ => None,
                    })
                    .map_or_else(
                        || !Overlay::needs_native_state(&self.wb),
                        |o| {
                            (!o.has_native_state() || n.supports_native_shift())
                                && o.allows_native_intro(&self.wb, incoming)
                        },
                    );
                let accepted = if let Some(epoch) = staged_only {
                    complete && epoch == current_epoch
                } else if first_file_join {
                    complete
                } else if let Some(NetEvent::PreparedSnapshotDone(snapshot)) = pending.last() {
                    pending.iter().rev().find_map(|ev| match ev {
                        NetEvent::CellShiftOverlay { overlay, .. } => Some(overlay),
                        _ => None,
                    }).is_some_and(|overlay| overlay.covers_pending_edits_since(
                        &self.wb, &snapshot.sheets, &n.takeover.saved, n.takeover.saved_settings.as_ref(),
                    )
                    // 重试前的断线期间可能又改过内容，甚至改回已保存的值。
                    // 与离开原房间时相比有变化的地方，接任者也必须一致。
                    && self.doc.collab.guest_rejoin.as_ref().filter(|r| r.retrying).is_none_or(|r|
                        overlay.covers_pending_edits_since(
                            &self.wb, &snapshot.sheets, &r.confirmed, Some(&r.confirmed_settings),
                        )))
                } else {
                    false
                };
                // A later handshake can update the reader's negotiated generation before
                // this frame is consumed. The typed notice follows its own Welcome.
                let announced = pending.iter().find_map(|ev| match ev {
                    NetEvent::ProtocolUpgradeNotice { negotiation, .. } => Some(negotiation.peer_gen()),
                    _ => None,
                });
                if complete && (!n.supports_extended_layout()
                    || announced.is_some_and(|g| g < sheetcore::sync::PROTOCOL_GEN_EXTENDED_LAYOUT))
                    && Overlay::needs_extended_layout(&self.wb)
                {
                    e = NetEvent::Denied(net::UNCONFIRMED_EXTENDED_LAYOUT.into());
                } else if complete && (!n.supports_filter_time()
                    || announced.is_some_and(|g| g < sheetcore::sync::PROTOCOL_GEN_FILTER_TIME))
                    && Overlay::needs_filter_time(&self.wb)
                {
                    e = NetEvent::Denied(net::UNCONFIRMED_FILTER_TIME.into());
                } else if complete && pending.iter().any(|ev|
                    matches!(ev, NetEvent::CellShiftOverlay { overlay, .. }
                        if !overlay.allows_external_pivot_intro(&self.wb)))
                {
                    e = NetEvent::Denied(net::UNCONFIRMED_EXTERNAL_PIVOT.into());
                } else if complete && !images_ok {
                    e = NetEvent::Denied(net::UNCONFIRMED_NATIVE_SOURCE.into());
                } else if accepted {
                    // 收齐后从清表到装入快照不能跨帧。此间手动退出会连同原连接
                    // 丢掉 frame_tail，导致清空的工作簿永远等不到终结事件。
                    replaying_intro = true;
                    let mut intro = pending.into_iter();
                    e = intro.next().expect("pending Welcome");
                    events_iter = intro.chain(events_iter).collect::<Vec<_>>().into_iter().peekable();
                } else if (first_file_join || staged_only.is_some()) && failed {
                    // 首次握手失败保留原来的断线重试、协议升级和拒绝原因处理。
                    e = pending.pop().expect("pending join failure");
                } else if failed && self.can_keep_guest_rejoin() {
                    // 还没核对就断开，不能认定接任者缺少修改。按连接失败处理，稍后重试。
                    e = pending.pop().expect("pending takeover failure");
                } else {
                    e = NetEvent::Denied(net::UNCONFIRMED_TAKEOVER.into());
                }
            }
            if matches!(e, NetEvent::Disconnected(_) | NetEvent::HostClosing { .. } | NetEvent::Denied(_))
                && let Some((uid, lost)) = self.net.as_mut().and_then(|n| n.takeover.reconnecting_guest.take())
                && uid == self.doc_uid
            {
                self.doc.collab.joined_doc = true;
                self.doc.collab.room_lost = lost;
            }
            // Keep the corresponding host write outstanding through the entire
            // dispatch, including early returns and across deferred frame tails.
            let _applying = self.net.as_ref().and_then(|net| net.mark_event_applying(&e));
            match e {
                net::NetEvent::CaptureCellShiftOverlay(reply) => {
                    let mut extra_replies = Vec::new();
                    while matches!(events_iter.peek(), Some(net::NetEvent::CaptureCellShiftOverlay(_))) {
                        if let Some(net::NetEvent::CaptureCellShiftOverlay(extra)) = events_iter.next() {
                            extra_replies.push(extra);
                        }
                    }
                    self.wb.calc_manual |= self.doc.calc.manual_calc;
                    let catalog = self.net.as_ref().and_then(|net| {
                        if net.hosting {
                            net.note_app_overlay_captured(&self.wb, self.doc.calc.manual_calc);
                            net.host_media_catalog()
                        } else {
                            None
                        }
                    });
                    let wb_snap = self.wb.clone();
                    spawn_overlay_capture(wb_snap, catalog, false, reply, extra_replies);
                }
                net::NetEvent::CaptureLegacyInlineOverlay(reply) => {
                    let mut extra_replies = Vec::new();
                    while matches!(
                        events_iter.peek(),
                        Some(net::NetEvent::CaptureLegacyInlineOverlay(_))
                    ) {
                        if let Some(net::NetEvent::CaptureLegacyInlineOverlay(extra)) =
                            events_iter.next()
                        {
                            extra_replies.push(extra);
                        }
                    }
                    self.wb.calc_manual |= self.doc.calc.manual_calc;
                    if let Some(net) = self.net.as_ref()
                        && net.hosting
                    {
                        net.note_app_overlay_captured(&self.wb, self.doc.calc.manual_calc);
                    }
                    let wb_snap = self.wb.clone();
                    spawn_overlay_capture(wb_snap, None, true, reply, extra_replies);
                }
                net::NetEvent::MediaAssetReady {
                    conn_gen,
                    sha256,
                    bytes,
                } => {
                    self.apply_guest_media_asset(
                        conn_gen,
                        sha256,
                        bytes,
                        budget.map(|(ctx, _)| ctx),
                    );
                }
                net::NetEvent::MediaAssetFailed {
                    conn_gen,
                    req_id,
                    sha256,
                    retryable,
                    reason,
                } => {
                    self.handle_guest_media_failed(
                        conn_gen,
                        req_id,
                        sha256,
                        retryable,
                        reason,
                        budget.map(|(ctx, _)| ctx),
                    );
                }
                net::NetEvent::CellShiftOverlay { overlay, seq } => {
                    self.doc.collab.shift_intro.overlay = Some((seq, overlay));
                }
                net::NetEvent::CheckCellShift { site, id: _, phase, patch, reply } => {
                    let _ = reply.send(self.validate_room_shift_request(site, phase, patch));
                }
                net::NetEvent::CellShiftCommitted { acked_op_ts, site, id, phase, patch, first_ts, snapshot, seq } => {
                    if snapshot {
                        let local_author = self
                            .net
                            .as_ref()
                            .is_some_and(|n| !n.hosting && n.site == site);
                        if local_author && !patch.cells.is_empty() {
                            let last_ts =
                                first_ts.saturating_add(patch.cells.len() as u64 - 1);
                            self.doc.collab.shift_intro
                                .committed_shift_ts_ranges
                                .push((first_ts, last_ts));
                        }
                        self.doc.collab.shift_intro.receipt = Some((id, phase, patch));
                    } else {
                        let pre_clock = self.doc.collab.peer.as_ref().map(|p| p.clock).unwrap_or(0);
                        let old_seq = self.doc.collab.shift_intro.applied_seq;
                        let patch_ref = patch.clone();
                        let overtaken = self.cells_overtaken_by_move(acked_op_ts);
                        if self.commit_room_cell_shift(site, id, phase, patch, first_ts) {
                            self.on_live_cell_shift_committed(
                                site,
                                phase,
                                &patch_ref,
                                first_ts,
                                seq,
                                old_seq,
                                pre_clock,
                            );
                            if let Some(net) = &self.net { net.ack_cell_shift(seq); }
                            self.keep_queued_coverage(&mut seen_gen);
                            self.resend_overtaken_cells(overtaken);
                        }
                    }
                }
                net::NetEvent::CheckRoomTx { site, phase, patch, reply } => {
                    let _ = reply.send(self.validate_room_tx_request(site, phase, patch));
                }
                net::NetEvent::CheckPivotSync { site, patch, reply } => {
                    let _ = reply.send(self.validate_pivot_sync_request(site, patch));
                }
                net::NetEvent::CheckSort { site, sheet, region, reply } => {
                    let _ = reply.send(self.validate_remote_sort_request(site, sheet, region));
                }
                net::NetEvent::PivotSyncCommitted { site, id, first_ts, seq, patch } => {
                    self.apply_committed_pivot_sync(site, id, first_ts, seq, patch);
                }
                net::NetEvent::PivotSyncRejected { id, reason } => {
                    self.handle_pivot_sync_rejected(id, reason);
                }
                net::NetEvent::CheckStructural { sheet, op, reply } => {
                    let prot_err = self
                        .wb
                        .sheets
                        .get(sheet)
                        .and_then(|s| s.protection.as_ref())
                        .filter(|p| p.sheet)
                        .and_then(|p| {
                            use sheetcore::protection::ProtOp;
                            use sheetcore::structural::Structural as S;
                            let need = match &op {
                                S::InsertRows { .. } => ProtOp::InsertRows,
                                S::DeleteRows { .. } => ProtOp::DeleteRows,
                                S::InsertCols { .. } => ProtOp::InsertColumns,
                                S::DeleteCols { .. } => ProtOp::DeleteColumns,
                            };
                            (!p.can(need)).then(|| format!("工作表受保护，不允许{}", op.label()))
                        });
                    let res = if let Some(err) = prot_err {
                        Err(err)
                    } else if self.doc.calc.deps_pending {
                        Err("大型工作簿正在后台构建依赖图，请稍候再操作".into())
                    } else {
                        sheetcore::tx::WorkbookTx::preflight(
                            &self.wb,
                            &sheetcore::tx::TxIntent::from_structural(sheet, &op),
                        )
                        .map_err(|err| err.message().into())
                    };
                    let _ = reply.send(res);
                }
                net::NetEvent::RoomTxCommitted { acked_op_ts, site, id, phase, patch, snapshot, seq, first_ts } => {
                    if snapshot {
                        if self.net.as_ref().is_some_and(|n| n.site == site) {
                            let op_count = patch.cell_op_count_for_phase(
                                !matches!(phase, sheetcore::sync::CellShiftPhase::Undo),
                            );
                            if op_count > 0 && first_ts > 0 {
                                self.doc
                                    .collab
                                    .shift_intro
                                    .committed_shift_ts_ranges
                                    .push((first_ts, first_ts + op_count as u64 - 1));
                            }
                        }
                        self.doc.collab.shift_intro.room_tx_receipt = Some((id, phase, patch));
                    } else {
                        let pre_clock = self.doc.collab.peer.as_ref().map(|p| p.clock).unwrap_or(0);
                        let old_seq = self.doc.collab.shift_intro.applied_seq;
                        let needs_ack = matches!(
                            *patch,
                            sheetcore::tx::RoomTxPatch::AxisPermute(_)
                                | sheetcore::tx::RoomTxPatch::CellShift(_)
                                | sheetcore::tx::RoomTxPatch::DeleteRowIntervals(_)
                                | sheetcore::tx::RoomTxPatch::AxisStructural(_)
                                | sheetcore::tx::RoomTxPatch::Subtotal(_)
                                | sheetcore::tx::RoomTxPatch::DeleteBandRows(_)
                        ) || matches!(
                            &*patch,
                            sheetcore::tx::RoomTxPatch::SheetTab(st) if st.changes_sheet_topology()
                        );
                        let may_add_media = matches!(
                            &*patch,
                            sheetcore::tx::RoomTxPatch::CanvasObjects(_)
                                | sheetcore::tx::RoomTxPatch::ConditionalPaste(_)
                                | sheetcore::tx::RoomTxPatch::SheetTab(_)
                                | sheetcore::tx::RoomTxPatch::Table(_)
                        );
                        let may_remove_media = matches!(
                            &*patch,
                            sheetcore::tx::RoomTxPatch::CanvasObjects(_)
                                | sheetcore::tx::RoomTxPatch::ConditionalPaste(_)
                                | sheetcore::tx::RoomTxPatch::SheetTab(_)
                        );
                        // H-17: Before applying a forward CanvasObjects delete, retain deleted
                        // in-memory floating picture bytes in Host undo cache (or Guest cache)
                        // so a later Undo of >8 MiB / batch >24 MiB pictures restores full bytes.
                        // The history keeps the bytes of the host's own deletions, so this
                        // cache is left to what the members delete.
                        if !matches!(phase, sheetcore::sync::CellShiftPhase::Undo)
                            && let sheetcore::tx::RoomTxPatch::CanvasObjects(cp) = &*patch
                            && let Some(net) = &self.net
                            && !(net.hosting && net.site == site)
                        {
                            for sp in &cp.canvas_sheets {
                                let Some(pd) = &sp.pictures else { continue };
                                let Some(sh) = self.wb.sheets.get(sp.sheet) else { continue };
                                let after_parts: std::collections::HashSet<&str> =
                                    pd.after.iter().map(|m| m.part.as_str()).collect();
                                for (bi, meta) in pd.before.iter().enumerate() {
                                    // Small pictures travel inside the patch; only the ones it
                                    // names by digest have to be kept for undo.
                                    if meta.sha256.is_none()
                                        || after_parts.contains(meta.part.as_str())
                                    {
                                        continue;
                                    }
                                    if let Some(live_pic) = sh.pictures.get(bi) {
                                        let bytes_opt = live_pic.data.clone().or_else(|| {
                                            (net.hosting && meta.sha256.is_some())
                                                .then(|| self.wb.read_picture_bytes(live_pic).map(Arc::new))
                                                .flatten()
                                        });
                                        if let Some(bytes) = bytes_opt
                                            && !bytes.is_empty()
                                        {
                                            let digest = sheetcore::pic::MediaDigest::of_arc(&bytes);
                                            if net.hosting {
                                                net.retain_host_undo_media(
                                                    digest.sha256,
                                                    Arc::clone(&bytes),
                                                );
                                            } else {
                                                net.guest_media_cache().put(
                                                    digest.sha256,
                                                    Arc::clone(&bytes),
                                                    true,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let undo_canvas_digests = if matches!(
                            phase,
                            sheetcore::sync::CellShiftPhase::Undo
                        ) && let sheetcore::tx::RoomTxPatch::CanvasObjects(cp) = &*patch
                        {
                            cp.deleted_unlined_picture_digests()
                        } else {
                            Vec::new()
                        };
                        let overtaken = if needs_ack {
                            self.cells_overtaken_by_move(acked_op_ts)
                        } else {
                            Vec::new()
                        };
                        if self.net.as_ref().is_some_and(|n| !n.hosting)
                            && matches!(&*patch, sheetcore::tx::RoomTxPatch::SheetTab(st) if st.unchanged_copy_prefix().is_some())
                        {
                            self.doc.collab.shift_intro.checked_copies.push((std::sync::Arc::downgrade(&patch), Vec::new(), acked_op_ts));
                        }
                        if self.commit_room_tx(site, id, phase, patch, seq, old_seq, pre_clock, first_ts) {
                            let is_hosting = self.net.as_ref().is_some_and(|n| n.hosting);
                            if !undo_canvas_digests.is_empty() {
                                self.reconcile_canvas_undo_media(
                                    &undo_canvas_digests,
                                    budget.map(|(ctx, _)| ctx),
                                );
                            }
                            if is_hosting {
                                if may_add_media && let Some(net) = &self.net {
                                    net.register_host_in_memory_media(&self.wb);
                                }
                            } else if may_remove_media
                                && (self.doc.collab.media.has_pending()
                                    || self.doc.collab.media.failed_count() > 0)
                            {
                                self.prune_obsolete_guest_media(budget.map(|(ctx, _)| ctx));
                            }
                            if needs_ack && let Some(net) = &self.net {
                                net.ack_room_tx(seq);
                            }
                            self.keep_queued_coverage(&mut seen_gen);
                            self.resend_overtaken_cells(overtaken);
                        }
                    }
                }
                net::NetEvent::Sort(plan, reply) => {
                    if !reply.pending() { continue; }
                    if let (Some(net), Some(target)) = (
                        &self.net,
                        crate::net_sort::SortTarget::capture(self.doc_uid, &self.wb, plan.sheet),
                    ) {
                        let sheet = self.wb.sheet(plan.sheet);
                        net.check_sort(target, plan, sheet.search_snapshot(), self.wb.styles.clone(), reply);
                    } else { let _ = reply.send(false); }
                }
                net::NetEvent::SortReady(target, batch, reply) => {
                    // A disconnected session drops the reply channel. A stale worker
                    // must never apply its sort to a later authoritative snapshot.
                    let accepted = batch.is_some() && target.valid(self.doc_uid,&self.wb);
                    if reply.send(accepted).is_ok() && accepted && let Some(batch) = batch {
                        self.apply_remote_sort(&batch);
                    }
                }
                net::NetEvent::LocalSortRepair(correction) => {
                    correction.chunks(|sheet,first,items| { self.repair_rejected_sort(sheet,first,items); true });
                }
                net::NetEvent::SortRepairs { sheet, first_ts, items } => {
                    self.repair_rejected_sort(sheet,first_ts,items);
                }
                net::NetEvent::SortRepairDone(first_ts) => {
                    if let Some(net) = &self.net { net.finish_sort(first_ts); }
                }
                net::NetEvent::Sorted(batch) => self.apply_remote_sort(&batch),
                net::NetEvent::ConfirmedStyles(items) => {
                    self.confirm_own_styles(items.iter().map(|(sh,r,c,s)| (*sh,*r,*c,s)));
                }
                net::NetEvent::ConfirmedStylePalette { sheet, palette, items } => {
                    self.confirm_own_styles(items.iter().filter_map(|&(r, c, idx)| {
                        palette.get(idx as usize).map(|st| (sheet, r, c, st))
                    }));
                }
                net::NetEvent::CommittedSortStyles(batch) => {
                    let palette = batch.styles.palette();
                    self.confirm_own_styles(batch.styles.entries().iter().filter_map(|&(r, c, idx)| {
                        palette.get(idx as usize).map(|st| (batch.plan.sheet, r, c, st.as_ref()))
                    }));
                }
                crate::net::NetEvent::LockOk { site, name, sheet, row, col } => {
                    let my_site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
                    if site == my_site {
                        let lock_probe =
                            std::env::var("SC_LOCK").is_ok() || std::env::var("SC_LOCK_TRY").is_ok();
                        let still_editing_target = self.doc.collab.pending_edit.is_some()
                            || self.editor.dv_alert.is_some()
                            || lock_probe
                            || (self.editing.is_some()
                                && self.editor.edit_sheet == Some(sheet)
                                && self.editor.edit_sel == Some((row, col)));
                        if !still_editing_target {
                            // 用户已在网络往返期间敲回车切走：立即退还迟到的租约，绝不残留锁定阻塞他人或下一格！
                            if let Some(net) = self.net.as_ref() {
                                net.release_lock(sheet, row, col);
                            }
                            self.doc.collab.locks.release(sheet, row, col, site);
                            continue;
                        }
                        let _ = self.doc.collab.locks.release_all_except(site, (sheet, row, col));
                        self.doc.collab.locks
                            .request(sheet, row, col, site, &name, self.lock_now());
                        self.doc.collab.my_lock = Some((sheet, row, col));
                        if lock_probe {
                            eprintln!("[lock] granted site={site} cell=({row},{col})");
                            self.probes.probe_done = true;
                        }
                        self.doc.collab.lock_renew = std::time::Instant::now();
                        if let Some(initial) = self.doc.collab.pending_edit.take() {
                            let (r, c) = (row, col);
                            let from_cell = initial.is_empty();
                            let buf = if from_cell {
                                let sh = self.wb.sheet(sheet);
                                match sh.get(r, c) {
                                    Some(cell) => cell
                                        .formula
                                        .as_deref()
                                        .map(|f| f.to_string())
                                        .unwrap_or_else(|| {
                                            let sid = sh.style_of(r, c);
                                            let st = self.wb.styles.get(sid);
                                            sheetcore::input_parse::format_cell_for_edit(
                                                self.wb.date_system,
                                                &cell.value,
                                                &st.format,
                                                self.wb.styles.quote_of(sid),
                                            )
                                        }),
                                    None => String::new(),
                                }
                            } else {
                                initial
                            };
                            let caret = buf.chars().count();
                            self.editing = Some(EditState {
                                opened_text: from_cell.then(|| buf.clone()),
                                buf,
                                spot: self.doc.collab.pending_spot,
                                complete_idx: 0,
                                alt_frame: u64::MAX,
                                caret,
                                caret_override: Some(caret),
                                focus_requested: true,
                                ..Default::default()
                            });
                            self.status = format!("正在编辑 {}", cell_name(r, c));
                        }
                    } else {
                        let _ = self.doc.collab.locks.release_all_except(site, (sheet, row, col));
                        self.doc.collab.locks
                            .request(sheet, row, col, site, &name, self.lock_now());
                        self.status = format!("{} 开始编辑 {}", name, cell_name(row, col));
                    }
                }
                crate::net::NetEvent::StructuralHistory(items) => {
                    // 先存着：文件还在后台读/重算，这会儿改会被随后的整份替换冲掉
                    if let Some(net) = &self.net {
                        net.note_structure(items.len());
                        self.doc.collab.shift_intro.sync_struct_rev(net.structure_seen());
                    }
                    // 全量重连到同一房间时，把重连暂存的未确认断线操作（单元格/样式/合并/粘贴）按断线期间新增的结构改动平移/过滤
                    if self.doc.collab.in_snapshot && !self.doc.collab.snapshot_is_delta {
                        self.shift_rejoin_outboxes_from_history(&items);
                    }
                    self.doc.collab.struct_history.extend(items);
                }
                crate::net::NetEvent::StructureRevision(revision) => {
                    if let Some(net) = &self.net { net.set_structure_revision(revision); }
                    self.doc.collab.shift_intro.sync_struct_rev(revision);
                }
                crate::net::NetEvent::StructuralRejected(reason) => {
                    if !self.workspace.polling_parked_collab {
                        self.ai_structural_reply(None, Some(&reason));
                        self.reject_ai_room_sheet(&reason);
                    }
                    if let Some(pending) = self.doc.collab.pending_transfer_move.take() {
                        let verb = if pending.copy { "复制" } else { "移动" };
                        self.doc.collab.transfer_move_rejected = Some((
                            format!(
                                "{verb}工作表「{}」到「{}」",
                                pending.placed_name, pending.dst_title
                            ),
                            reason.clone(),
                        ));
                    }
                    self.doc.collab.shift_intro.sheet_ai_undo = None;
                    self.reject_queued_paste(&reason);
                    if let Some(net) = &self.net { net.finish_structure(); }
                    self.set_status_warn(reason);
                }
                crate::net::NetEvent::Structural { site, sheet, op } => {
                    let is_guest = self.net.as_ref().is_some_and(|n| !n.hosting);
                    if let Some(net) = &self.net {
                        net.note_structure(1);
                        self.doc.collab.shift_intro.sync_struct_rev(net.structure_seen());
                        if !net.hosting && net.site == site {
                            net.finish_structure();
                            if sheet < self.wb.sheets.len() {
                                let pre_cov = self.capture_pre_structural_coverage();
                                let before = self.undo.checkpoint();
                                self.apply_local_structural(sheet, op.clone());
                                let ids = self.undo.ids_since(before);
                                if !self.workspace.polling_parked_collab {
                                    self.ai_structural_reply(Some((sheet, &op, ids.last().copied())), None);
                                }
                                self.doc.collab.struct_history.push((sheet, op));
                                self.retire_struct_history();
                                self.record_post_structural_coverage(pre_cov);
                            } else if !self.workspace.polling_parked_collab {
                                self.ai_structural_reply(None, Some("目标工作表已关闭"));
                            }
                            continue;
                        }
                    }
                    if sheet < self.wb.sheets.len() {
                        let pre_cov = is_guest.then(|| self.capture_pre_structural_coverage());
                        let target_sheet_name = self.wb.sheets[sheet].name.clone();
                        let updates = self.structural_updates(sheet, &op);
                        let label = op.label();
                        let sh = &self.wb.sheets[sheet];
                        let source = (sh.identity,sh.coordinate_revision());
                        sheetcore::structural::apply_structural_wb(&mut self.wb, sheet, &op);
                        self.follow_revision_axis(sheet, source, &op);
                        self.shift_collab_coordinates(sheet, &op);
                        self.doc.collab.struct_history.push((sheet, op.clone()));
                        self.retire_struct_history();
                        let (u_depth, r_depth) = self.undo.depth();
                        let cleared_local_undo = u_depth > 0 || r_depth > 0;
                        // 远端插删行/列已改变全表坐标基准，清空本地撤销栈避免旧坐标回放写错行/列
                        self.undo.clear();
                        self.tasks.last_edit = Some(std::time::Instant::now());
                        self.wb.dirty = true;
                        self.doc_gen = self.doc_gen.wrapping_add(1);
                        if let Some(pre) = pre_cov {
                            self.record_post_structural_coverage(pre);
                        }
                        if self.workspace.polling_parked_collab {
                            self.doc.calc.last_seen_coord_epoch = self.wb.coord_epoch();
                        } else if !self.sync_coord_epoch_side_effects() {
                            self.caches.cf_stats_gen = u64::MAX;
                            self.caches.invalid_gen = u64::MAX;
                            self.caches.cf_cache = None;
                            self.caches.cf_inputs.grid.invalidate_viewport();
                        }
                        self.recalc_after_structural(updates);
                        self.propagate_external_ref_changes(
                            &[sheetcore::xlinks::ExternalRefChange::from_structural(
                                target_sheet_name,
                                sheet,
                                &op,
                            )],
                            None,
                        );
                        self.audit_note_structural(Some(site), sheet, &op, None);
                        self.record_remote_note_revision(site, "远端结构改动", sheet, label.clone());
                        let who = self.peer_display_name(site);
                        let base_msg = if site != 0 {
                            format!("{who}：{label}")
                        } else {
                            format!("收到远端改动：{label}")
                        };
                        if cleared_local_undo {
                            self.set_status_warn(format!("{base_msg}（本地撤销记录已清空）"));
                        } else {
                            self.set_status_info(base_msg);
                        }
                    }
                }
                ev @ (crate::net::NetEvent::Styles { .. }
                | crate::net::NetEvent::StylePalette { .. }) => {
                    let hosting = self.net.as_ref().is_some_and(|n| n.hosting);
                    let shared_cells_only = !hosting
                        && self.tasks.saving.is_none()
                        && self.only_shared_cell_edits();
                    let mut applied_count = 0usize;
                    let mut first_sheet: Option<usize> = None;
                    let mut revert_by_sheet: std::collections::BTreeMap<
                        usize,
                        Vec<(u32, u32, sheetcore::style::CellStyle)>,
                    > = std::collections::BTreeMap::new();
                    let (site, snapshot) = match &ev {
                        crate::net::NetEvent::Styles { site, snapshot, .. }
                        | crate::net::NetEvent::StylePalette { site, snapshot, .. } => {
                            (*site, *snapshot)
                        }
                        _ => unreachable!(),
                    };
                    // A palette can additionally produce one sanitized
                    // locked/hidden variant per target. Keep the old IDs until
                    // the entire frame fits; never apply the fallback ID 0.
                    let max_allocations = match &ev {
                        crate::net::NetEvent::StylePalette { items, palette, .. } => {
                            palette.len().saturating_add(if hosting && !snapshot { items.len() } else { 0 })
                        }
                        crate::net::NetEvent::Styles { items, .. } => items.len(),
                        _ => unreachable!(),
                    };
                    let old_styles = (max_allocations > (u16::MAX as usize).saturating_sub(self.wb.styles.len()))
                        .then(|| self.wb.styles.clone());
                    let mut resolved: Vec<(usize, u32, u32, u16)> = Vec::new();
                    match ev {
                        crate::net::NetEvent::StylePalette {
                            sheet,
                            palette,
                            items,
                            ..
                        } => {
                            if sheet < self.wb.sheets.len() {
                                let prot = if hosting && !snapshot {
                                    self.wb.sheets[sheet]
                                        .protection
                                        .as_ref()
                                        .filter(|p| p.sheet)
                                        .cloned()
                                } else {
                                    None
                                };
                                resolved.reserve(items.len());
                                if let Some(p) = prot {
                                    if !p.can(sheetcore::protection::ProtOp::FormatCells) {
                                        let rev = revert_by_sheet.entry(sheet).or_default();
                                        for (row, col, _) in items {
                                            let cur_id = self.wb.sheets[sheet].style_of(row, col);
                                            rev.push((
                                                row,
                                                col,
                                                self.wb.styles.get(cur_id).clone(),
                                            ));
                                        }
                                    } else {
                                        // Intern palette styles once, and lazily cache locked/hidden-sanitized
                                        // variants per `(palette_idx, locked, hidden)`.
                                        let base_ids: Vec<u16> = palette
                                            .iter()
                                            .map(|st| self.wb.styles.intern(st.clone()))
                                            .collect();
                                        let mut san_cache: std::collections::HashMap<
                                            (u16, bool, bool),
                                            (u16, sheetcore::style::CellStyle),
                                        > = std::collections::HashMap::new();
                                        let rev = revert_by_sheet.entry(sheet).or_default();
                                        for (row, col, idx) in items {
                                            let Some(pal_st) = palette.get(idx as usize) else {
                                                continue;
                                            };
                                            let cur_id = self.wb.sheets[sheet].style_of(row, col);
                                            let (cur_locked, cur_hidden) = {
                                                let cur_st = self.wb.styles.get(cur_id);
                                                (cur_st.locked, cur_st.hidden)
                                            };
                                            let id = if pal_st.locked != cur_locked
                                                || pal_st.hidden != cur_hidden
                                            {
                                                let key = (idx, cur_locked, cur_hidden);
                                                let (san_id, san_st) =
                                                    san_cache.entry(key).or_insert_with(|| {
                                                        let mut s = pal_st.clone();
                                                        s.locked = cur_locked;
                                                        s.hidden = cur_hidden;
                                                        let sid = self.wb.styles.intern(s.clone());
                                                        (sid, s)
                                                    });
                                                rev.push((row, col, san_st.clone()));
                                                *san_id
                                            } else {
                                                base_ids[idx as usize]
                                            };
                                            resolved.push((sheet, row, col, id));
                                        }
                                        if rev.is_empty() {
                                            revert_by_sheet.remove(&sheet);
                                        }
                                    }
                                } else {
                                    // Unprotected fast path: intern each palette entry ONCE (`O(palette.len())`),
                                    // eliminating 200k per-cell `CellStyle::clone()` + hash/intern lookups!
                                    let base_ids: Vec<u16> = palette
                                        .into_iter()
                                        .map(|st| self.wb.styles.intern(st))
                                        .collect();
                                    for (row, col, idx) in items {
                                        if let Some(&id) = base_ids.get(idx as usize) {
                                            resolved.push((sheet, row, col, id));
                                        }
                                    }
                                }
                            }
                        }
                        crate::net::NetEvent::Styles { items, .. } => {
                            let mut intern_cache: std::collections::HashMap<
                                u64,
                                Vec<(sheetcore::style::CellStyle, u16)>,
                            > = std::collections::HashMap::new();
                            resolved.reserve(items.len());
                            for (sheet, row, col, mut st) in items {
                                if sheet >= self.wb.sheets.len() {
                                    continue;
                                }
                                if hosting && !snapshot {
                                    if let Some(p) = self.wb.sheets[sheet]
                                        .protection
                                        .as_ref()
                                        .filter(|p| p.sheet)
                                    {
                                        let cur_id = self.wb.sheets[sheet].style_of(row, col);
                                        let cur_st = self.wb.styles.get(cur_id).clone();
                                        if !p.can(sheetcore::protection::ProtOp::FormatCells) {
                                            revert_by_sheet
                                                .entry(sheet)
                                                .or_default()
                                                .push((row, col, cur_st));
                                            continue;
                                        }
                                        // 即使允许设置单元格格式，也不允许访客篡改锁定/隐藏公式标志以绕过工作表保护
                                        if st.locked != cur_st.locked || st.hidden != cur_st.hidden {
                                            st.locked = cur_st.locked;
                                            st.hidden = cur_st.hidden;
                                            revert_by_sheet
                                                .entry(sheet)
                                                .or_default()
                                                .push((row, col, st.clone()));
                                        }
                                    }
                                }
                                let h = sheetcore::sync::cell_style_hash(&st);
                                let bucket = intern_cache.entry(h).or_default();
                                let id = if let Some(&(_, id)) =
                                    bucket.iter().find(|(s, _)| s == &st)
                                {
                                    id
                                } else {
                                    let id = self.wb.styles.intern(st.clone());
                                    bucket.push((st, id));
                                    id
                                };
                                resolved.push((sheet, row, col, id));
                            }
                        }
                        _ => unreachable!(),
                    }
                    if let Some(old) = old_styles
                        && old.allocation_failures() != self.wb.styles.allocation_failures()
                    {
                        self.wb.styles = old;
                        if hosting && !snapshot {
                            for (sheet, row, col, _) in resolved.drain(..) {
                                let sid = self.wb.sheets[sheet].style_of(row, col);
                                revert_by_sheet.entry(sheet).or_default()
                                    .push((row, col, self.wb.styles.get(sid).clone()));
                            }
                            for (sheet, items) in &mut revert_by_sheet {
                                // Discard attempted sanitized styles too.
                                for (r, c, st) in items.iter_mut() {
                                    *st = self.wb.styles.get(self.wb.sheets[*sheet].style_of(*r, *c)).clone();
                                }
                                items.sort_unstable_by_key(|x| (x.0,x.1));
                                items.dedup_by_key(|x| (x.0,x.1));
                            }
                        } else {
                            self.set_status_warn("样式数量已达上限，协作样式未应用。请联系主持人核对原文件");
                            continue;
                        }
                        self.set_status_warn("样式数量已达上限，协作样式未应用");
                    }
                    for (sheet, row, col, id) in resolved {
                        self.wb.sheet_mut(sheet).set_style(row, col, id);
                        if first_sheet.is_none() {
                            first_sheet = Some(sheet);
                        }
                        applied_count += 1;
                    }
                    if !revert_by_sheet.is_empty() {
                        if let Some(net) = self.net.as_ref() {
                            for (sheet, rev) in revert_by_sheet {
                                net.broadcast_style(sheet, rev);
                            }
                        }
                    }
                    if !snapshot && applied_count > 0 {
                        self.finish_remote_style_batch();
                        if let Some(sh) = first_sheet {
                            let summary = format!("格式变更（{applied_count} 格）");
                            self.audit_note_remote_bulk(site, sh, "格式变更", summary.clone());
                            self.record_remote_note_revision(
                                site,
                                "远端格式变更",
                                sh,
                                summary,
                            );
                        }
                    }
                    if snapshot {
                        self.doc_gen = self.doc_gen.wrapping_add(1);
                    }
                    if (snapshot || applied_count > 0) && shared_cells_only {
                        crate::collab_session::preserve_shared_cell_generation(
                            self.doc_uid,
                            self.doc_gen,
                            &mut self.doc.collab,
                        );
                    }
                }
                axis_ev @ (crate::net::NetEvent::AxisStyles { .. }
                | crate::net::NetEvent::AxisStyleSpans { .. }) => {
                    let (site, sheet, snapshot, legacy_opt, span_opt) = match axis_ev {
                        crate::net::NetEvent::AxisStyles {
                            site,
                            sheet,
                            patch,
                            snapshot,
                        } => (site, sheet, snapshot, Some(patch), None),
                        crate::net::NetEvent::AxisStyleSpans {
                            site,
                            sheet,
                            patch,
                            snapshot,
                        } => {
                            if !patch.is_within_limits() {
                                continue;
                            }
                            (site, sheet, snapshot, None, Some(patch))
                        }
                        _ => unreachable!(),
                    };
                    if sheet < self.wb.sheets.len() {
                        let hosting = self.net.as_ref().is_some_and(|n| n.hosting);
                        let shared_cells_only = !hosting
                            && self.tasks.saving.is_none()
                            && self.only_shared_cell_edits();
                        let (row_styles_ok_before, col_styles_ok_before) =
                            crate::collab_session::sheet_axis_styles_covered(
                                self.doc_uid,
                                &self.wb.sheets[sheet],
                                &self.doc.collab,
                            );
                        let prot = if hosting && !snapshot {
                            self.wb.sheets[sheet]
                                .protection
                                .as_ref()
                                .filter(|p| p.sheet)
                                .cloned()
                        } else {
                            None
                        };
                        let allow_rows = prot
                            .as_ref()
                            .is_none_or(|p| p.can(sheetcore::protection::ProtOp::FormatRows));
                        let allow_cols = prot
                            .as_ref()
                            .is_none_or(|p| p.can(sheetcore::protection::ProtOp::FormatColumns));
                        let own = !snapshot && !hosting && self.net.as_ref().is_some_and(|n| n.site == site);
                        let mut applied = 0usize;
                        let patch = if let Some(span_patch) = span_opt {
                            let mut palette_overflow = false;
                            if prot.is_none()
                                && span_patch.palette.len() > (u16::MAX as usize).saturating_sub(self.wb.styles.len())
                            {
                                let mut candidate = self.wb.styles.clone();
                                for st in &span_patch.palette {
                                    candidate.intern(st.clone());
                                }
                                palette_overflow = candidate.allocation_failures() != self.wb.styles.allocation_failures();
                                if !palette_overflow {
                                    self.wb.styles = candidate;
                                } else if !hosting || snapshot {
                                    self.set_status_warn("样式数量已达上限，协作行列格式未应用。请联系主持人核对原文件");
                                    continue;
                                }
                            }
                            if prot.is_none() && !palette_overflow {
                                let pal_ids: Vec<u16> = span_patch
                                    .palette
                                    .iter()
                                    .map(|st| self.wb.styles.intern(st.clone()))
                                    .collect();
                                let build_ranges =
                                    |spans: &[(u32, u32, Option<u16>)]| -> (Vec<(u32, u32, u16)>, usize) {
                                        let mut out = Vec::with_capacity(spans.len());
                                        let mut count = 0usize;
                                        for &(lo, hi, idx) in spans {
                                            if lo > hi {
                                                continue;
                                            }
                                            let sid = match idx {
                                                None => 0,
                                                Some(i) => match pal_ids.get(i as usize) {
                                                    Some(&id) => id,
                                                    None => continue,
                                                },
                                            };
                                            out.push((lo, hi, sid));
                                            count = count.saturating_add((hi - lo) as usize + 1);
                                        }
                                        (out, count)
                                    };
                                let (row_ranges, row_count) = build_ranges(&span_patch.rows);
                                let (col_ranges, col_count) = build_ranges(&span_patch.cols);
                                if let Some(sh) = self.wb.sheets.get_mut(sheet) {
                                    let prev_loading = sh.loading;
                                    let revision = sh.display_style_revision();
                                    if snapshot {
                                        sh.loading = true;
                                    }
                                    if !row_ranges.is_empty() {
                                        if row_ranges.windows(2).all(|w| w[0].1 < w[1].0) {
                                            sh.set_row_styles_ranges(row_ranges);
                                        } else {
                                            for r in row_ranges {
                                                sh.set_row_styles_ranges(std::iter::once(r));
                                            }
                                        }
                                        applied = applied.saturating_add(row_count);
                                    }
                                    if !col_ranges.is_empty() {
                                        if col_ranges.windows(2).all(|w| w[0].1 < w[1].0) {
                                            sh.set_col_styles_ranges(col_ranges);
                                        } else {
                                            for c in col_ranges {
                                                sh.set_col_styles_ranges(std::iter::once(c));
                                            }
                                        }
                                        applied = applied.saturating_add(col_count);
                                    }
                                    if snapshot {
                                        sh.loading = prev_loading;
                                    } else if own && revision == sh.display_style_revision() {
                                        continue;
                                    }
                                }
                                sheetcore::sync::AxisStylePatch::default()
                            } else if palette_overflow || span_patch.total_indices() > 2_048 {
                                let mut rev_pal: Vec<sheetcore::style::CellStyle> = Vec::new();
                                let mut rev_map: std::collections::HashMap<u16, u16> =
                                    std::collections::HashMap::new();
                                let mut intern_auth = |sid: u16| -> Option<u16> {
                                    if sid == 0 {
                                        return None;
                                    }
                                    if let Some(&idx) = rev_map.get(&sid) {
                                        return Some(idx);
                                    }
                                    let idx = u16::try_from(rev_pal.len()).ok()?;
                                    rev_pal.push(self.wb.styles.get(sid).clone());
                                    rev_map.insert(sid, idx);
                                    Some(idx)
                                };
                                let sh = self.wb.sheet(sheet);
                                let mut collect_rev = |req: &[(u32, u32, Option<u16>)],
                                                       existing: &[sheetcore::layout::StyleSpan]|
                                 -> Vec<(u32, u32, Option<u16>)> {
                                    let mut out = Vec::new();
                                    for &(lo, hi, _) in req {
                                        let mut cur = lo;
                                        for span in existing {
                                            let (slo, shi, sid) =
                                                (span.start, span.end, span.style_id);
                                            if shi < lo {
                                                continue;
                                            }
                                            if slo > hi {
                                                break;
                                            }
                                            if slo > cur {
                                                out.push((cur, slo - 1, None));
                                            }
                                            let seg_lo = cur.max(slo);
                                            let seg_hi = hi.min(shi);
                                            out.push((seg_lo, seg_hi, intern_auth(sid)));
                                            if seg_hi == u32::MAX {
                                                cur = u32::MAX;
                                                break;
                                            }
                                            cur = seg_hi + 1;
                                        }
                                        if cur <= hi {
                                            out.push((cur, hi, None));
                                        }
                                    }
                                    out
                                };
                                let rev_rows = collect_rev(&span_patch.rows, sh.row_styles.spans());
                                let rev_cols = collect_rev(&span_patch.cols, sh.col_styles.spans());
                                let rev_span = sheetcore::sync::AxisStyleSpanPatch {
                                    palette: rev_pal,
                                    rows: rev_rows,
                                    cols: rev_cols,
                                };
                                let reason = if palette_overflow {
                                    protected_axis::STYLE_LIMIT_MESSAGE
                                } else {
                                    protected_axis::LIMIT_MESSAGE
                                };
                                if let Some(net) = &self.net {
                                    net.reject_axis_styles(sheet, [rev_span], site, reason);
                                }
                                self.status = reason.into();
                                continue;
                            } else {
                                let mut first = sheetcore::sync::AxisStylePatch::default();
                                span_patch.for_each_legacy_chunk(2_048, |ch| {
                                    first = ch;
                                    false
                                });
                                first
                            }
                        } else {
                            legacy_opt.unwrap_or_default()
                        };
                        let mut revert_patch = sheetcore::sync::AxisStylePatch::default();
                        let mut intersections = protected_axis::ProtectedRowIntersections::default();
                        if prot.is_some() && allow_rows && !patch.rows.is_empty() {
                            let sh = self.wb.sheet(sheet);
                            let rows = patch.rows.iter().map(|(row, style)| {
                                let old = self.wb.styles.get(sh.row_styles.get(row).copied().unwrap_or(0));
                                (*row, protected_axis::has_sanitized_default(old, style.as_ref(), self.wb.styles.get(0)),
                                    style.as_ref().map_or(0, |st| st.font.len() + st.format.len()))
                            });
                            if protected_axis::exceeds_budget(&self.wb, sheet, rows) {
                                for (row, _) in patch.rows {
                                    let style = sh.row_styles.get(&row).map(|&id| self.wb.styles.get(id).clone());
                                    revert_patch.rows.push((row, style));
                                }
                                for (col, _) in patch.cols {
                                    let style = sh.col_styles.get(&col).map(|&id| self.wb.styles.get(id).clone());
                                    revert_patch.cols.push((col, style));
                                }
                                if let Some(net) = &self.net {
                                    net.broadcast_protected_axis_corrections(sheet, revert_patch, std::iter::empty(), Some(site));
                                }
                                self.status = protected_axis::LIMIT_MESSAGE.into();
                                continue;
                            }
                        }
                        let remaining = (u16::MAX as usize).saturating_sub(self.wb.styles.len());
                        let axis_count = patch.rows.len().saturating_add(patch.cols.len());
                        let crossing_bound = if prot.is_some() && allow_rows {
                            patch.rows.len().saturating_mul(self.wb.sheet(sheet).col_styles.len())
                        } else {
                            0
                        };
                        let saved = (axis_count.saturating_add(crossing_bound) > remaining).then(|| {
                            let rows = patch.rows.iter().map(|entry| entry.0).collect::<Vec<_>>();
                            let cols = patch.cols.iter().map(|entry| entry.0).collect::<Vec<_>>();
                            (self.wb.styles.clone(), self.wb.sheet(sheet).clone(), rows, cols)
                        });
                        for (r, st_opt) in patch.rows {
                            if !allow_rows {
                                let cur = self.wb.sheets[sheet].row_styles.get(&r).copied().unwrap_or(0);
                                let auth = (cur != 0).then(|| self.wb.styles.get(cur).clone());
                                revert_patch.rows.push((r, auth));
                                continue;
                            }
                            let old_row_sid =
                                self.wb.sheets[sheet].row_styles.get(&r).copied().unwrap_or(0);
                            let sanitized_opt = if prot.is_some() {
                                let cur_st = self.wb.styles.get(old_row_sid).clone();
                                match st_opt {
                                    Some(mut st) => {
                                        if st.locked != cur_st.locked || st.hidden != cur_st.hidden {
                                            st.locked = cur_st.locked;
                                            st.hidden = cur_st.hidden;
                                            revert_patch.rows.push((r, Some(st.clone())));
                                        }
                                        Some(st)
                                    }
                                    None => {
                                        let def_st = sheetcore::style::CellStyle::default();
                                        if def_st.locked != cur_st.locked
                                            || def_st.hidden != cur_st.hidden
                                        {
                                            let mut fixed = def_st;
                                            fixed.locked = cur_st.locked;
                                            fixed.hidden = cur_st.hidden;
                                            revert_patch.rows.push((r, Some(fixed.clone())));
                                            Some(fixed)
                                        } else {
                                            None
                                        }
                                    }
                                }
                            } else {
                                st_opt
                            };
                            let id = match sanitized_opt {
                                Some(st) => self.wb.styles.intern(st),
                                None => 0,
                            };
                            if own && old_row_sid == id { continue; }
                            let unchanged_snapshot = snapshot
                                && ((old_row_sid == 0 && id == 0)
                                    || (old_row_sid != 0
                                        && id != 0
                                        && self.wb.styles.get(old_row_sid)
                                            == self.wb.styles.get(id)));
                            if unchanged_snapshot {
                                if old_row_sid != id {
                                    self.wb.sheet_mut(sheet).set_row_style_loaded(r, id);
                                }
                            } else {
                                self.wb.sheet_mut(sheet).set_row_style(r, id);
                            }
                            if prot.is_some() {
                                intersections.preserve(&mut self.wb, sheet, r, old_row_sid, id);
                            }
                            applied += 1;
                        }
                        for (c, st_opt) in patch.cols {
                            if !allow_cols {
                                let cur = self.wb.sheets[sheet].col_styles.get(&c).copied().unwrap_or(0);
                                let auth = (cur != 0).then(|| self.wb.styles.get(cur).clone());
                                revert_patch.cols.push((c, auth));
                                continue;
                            }
                            let old_col_sid =
                                self.wb.sheets[sheet].col_styles.get(&c).copied().unwrap_or(0);
                            let sanitized_opt = if prot.is_some() {
                                let cur_st = self.wb.styles.get(old_col_sid).clone();
                                match st_opt {
                                    Some(mut st) => {
                                        if st.locked != cur_st.locked || st.hidden != cur_st.hidden {
                                            st.locked = cur_st.locked;
                                            st.hidden = cur_st.hidden;
                                            revert_patch.cols.push((c, Some(st.clone())));
                                        }
                                        Some(st)
                                    }
                                    None => {
                                        let def_st = sheetcore::style::CellStyle::default();
                                        if def_st.locked != cur_st.locked
                                            || def_st.hidden != cur_st.hidden
                                        {
                                            let mut fixed = def_st;
                                            fixed.locked = cur_st.locked;
                                            fixed.hidden = cur_st.hidden;
                                            revert_patch.cols.push((c, Some(fixed.clone())));
                                            Some(fixed)
                                        } else {
                                            None
                                        }
                                    }
                                }
                            } else {
                                st_opt
                            };
                            let id = match sanitized_opt {
                                Some(st) => self.wb.styles.intern(st),
                                None => 0,
                            };
                            if own && old_col_sid == id { continue; }
                            let unchanged_snapshot = snapshot
                                && ((old_col_sid == 0 && id == 0)
                                    || (old_col_sid != 0
                                        && id != 0
                                        && self.wb.styles.get(old_col_sid)
                                            == self.wb.styles.get(id)));
                            if unchanged_snapshot {
                                if old_col_sid != id {
                                    self.wb.sheet_mut(sheet).set_col_style_loaded(c, id);
                                }
                            } else {
                                self.wb.sheet_mut(sheet).set_col_style(c, id);
                            }
                            applied += 1;
                        }
                        if let Some((styles, old, rows, cols)) = saved
                            && styles.allocation_failures() != self.wb.styles.allocation_failures()
                        {
                            self.wb.sheets[sheet] = old;
                            self.wb.styles = styles;
                            self.set_status_warn(protected_axis::STYLE_LIMIT_MESSAGE);
                            if let Some(net) = self.net.as_ref().filter(|_| hosting && !snapshot) {
                                // Restore the full patch, including changes that used an
                                // existing style. Never send intersections from tentative ids.
                                let sh = self.wb.sheet(sheet);
                                let prior = |id: Option<&u16>| id.map(|&sid| self.wb.styles.get(sid).clone());
                                revert_patch.rows = rows.into_iter().map(|r| (r, prior(sh.row_styles.get(&r)))).collect();
                                revert_patch.cols = cols.into_iter().map(|c| (c, prior(sh.col_styles.get(&c)))).collect();
                                let chunks = sheetcore::sync::AxisStyleSpanPatch::from_legacy_chunks(&revert_patch);
                                net.reject_axis_styles(sheet, chunks, site, protected_axis::STYLE_LIMIT_MESSAGE);
                            }
                            continue;
                        }
                        if let Some(net) = self.net.as_ref().filter(|_| prot.is_some()) {
                            net.broadcast_protected_axis_corrections(
                                sheet, revert_patch, intersections.into_wire_styles(&self.wb.styles), None,
                            );
                        }
                        if !snapshot && applied > 0 {
                            self.finish_remote_style_batch();
                            let summary = format!("整行/整列格式变更（{applied} 项）");
                            self.audit_note_remote_bulk(site, sheet, "格式变更", summary.clone());
                            self.record_remote_note_revision(
                                site,
                                "远端格式变更",
                                sheet,
                                summary,
                            );
                        }
                        if snapshot {
                            self.doc_gen = self.doc_gen.wrapping_add(1);
                        }
                        if (snapshot || applied > 0) && !hosting {
                            crate::collab_session::mark_sheet_axis_styles_synced(
                                self.doc_uid,
                                &self.wb.sheets[sheet],
                                &mut self.doc.collab,
                                row_styles_ok_before,
                                col_styles_ok_before,
                            );
                            if shared_cells_only {
                                crate::collab_session::preserve_shared_cell_generation(
                                    self.doc_uid,
                                    self.doc_gen,
                                    &mut self.doc.collab,
                                );
                            }
                        }
                    }
                }
                crate::net::NetEvent::Merge { site, sheet, rect, on } => {
                    if sheet < self.wb.sheets.len() {
                        let hosting = self.net.as_ref().is_some_and(|n| n.hosting);
                        let shared_cells_only = !hosting
                            && self.tasks.saving.is_none()
                            && self.only_shared_cell_edits();
                        let blocked = hosting
                            && self.wb.sheets[sheet]
                                .protection
                                .as_ref()
                                .is_some_and(|p| {
                                    p.sheet
                                        && (!p.can(sheetcore::protection::ProtOp::FormatCells)
                                            || Self::rect_has_protected_locked_cell(
                                                &self.wb,
                                                &self.wb.sheets[sheet],
                                                rect,
                                            ))
                                });
                        if blocked {
                            if let Some(net) = self.net.as_ref() {
                                let cur_merged = self.wb.sheets[sheet].merges.contains(&rect);
                                if cur_merged != on {
                                    net.broadcast_merge(sheet, rect, cur_merged);
                                }
                            }
                        } else {
                            let own = self.net.as_ref().is_some_and(|n| n.site == site);
                            let sh = self.wb.sheet_mut(sheet);
                            if own {
                                let pending = &mut self.doc.collab.shift_intro.unconfirmed_merges;
                                if let Some(i) = pending.iter().position(|&item| item == (sh.identity, rect, on)) {
                                    pending.remove(i);
                                }
                            }
                            if own && on && sh.merges.at(rect.0, rect.1) == Some(rect) {
                                continue;
                            }
                            let rev = sh.merges_revision();
                            if on {
                                sh.merge_range(rect.0, rect.1, rect.2, rect.3);
                            } else {
                                sh.unmerge_range(rect.0, rect.1, rect.2, rect.3);
                            }
                            if own && rev == sh.merges_revision() {
                                continue;
                            }
                            merged_result_changed = merged_result_changed
                                || (rev != sh.merges_revision()
                                    && crate::tx_exec::merge_needs_calculation(
                                        &self.wb,
                                        &self.doc.calc,
                                        [(sheet, rect)],
                                    ));
                            self.tasks.last_edit = Some(std::time::Instant::now());
                            self.wb.dirty = true;
                            self.audit_note_merge(Some(site), sheet, rect);
                            let note = format!(
                                "{} {}:{}{}",
                                if on { "合并" } else { "取消合并" },
                                cell_name(rect.0, rect.1),
                                sheetcore::model::col_label(rect.3),
                                rect.2 + 1
                            );
                            self.record_remote_note_revision(site, "远端合并变更", sheet, note);
                            self.doc_gen = self.doc_gen.wrapping_add(1);
                            if shared_cells_only {
                                crate::collab_session::preserve_shared_cell_generation(
                                    self.doc_uid,
                                    self.doc_gen,
                                    &mut self.doc.collab,
                                );
                            }
                        }
                    }
                }
                crate::net::NetEvent::LockDeny { holder, holder_name, sheet, row, col } => {
                    if holder != 0 {
                        let _ = self.doc.collab.locks.release_all_except(holder, (sheet, row, col));
                        self.doc.collab.locks
                            .request(sheet, row, col, holder, &holder_name, self.lock_now());
                    }
                    self.doc.collab.pending_edit = None;
                    if self.doc.collab.requested_lock == Some((sheet, row, col)) {
                        self.doc.collab.requested_lock = None;
                    }
                    if self.editing.is_some()
                        && self.editor.edit_sheet == Some(sheet)
                        && self.editor.edit_sel == Some((row, col))
                    {
                        self.editing = None;
                    }
                    if std::env::var("SC_LOCK").is_ok() || std::env::var("SC_LOCK_TRY").is_ok() {
                        eprintln!("[lock] denied by {holder_name} cell=({row},{col})");
                        if std::env::var("SC_LOCK_RETRY").is_err() {
                            self.probes.probe_done = true;
                        } else {
                            self.probes.probe_at = std::time::Instant::now()
                                - std::time::Duration::from_secs(2);
                        }
                    }
                    self.status = format!(
                        "{} 正在编辑 {}，同一格只能一个人改",
                        holder_name,
                        cell_name(row, col)
                    );
                }
                crate::net::NetEvent::WriteRejected {
                    holder,
                    holder_name,
                    sheet,
                    row,
                    col,
                    revert_ops,
                    revert_styles,
                    revert_axis_styles,
                    revert_merge,
                    denied_ts,
                } => {
                    // Cells refused at their old position were sent again when the move arrived.
                    let moved = holder == 0 && holder_name == net::MOVED_WRITE_MESSAGE;
                    let resent = moved
                        && revert_styles.is_empty()
                        && revert_axis_styles.is_none()
                        && revert_merge.is_none();
                    let refused_through = match denied_ts {
                        0 if moved => self.doc.collab.shift_intro.pre_shift_stale_ts,
                        0 => u64::MAX,
                        ts => ts,
                    };
                    if holder != 0 {
                        let _ = self.doc.collab.locks.release_all_except(holder, (sheet, row, col));
                        self.doc.collab.locks
                            .request(sheet, row, col, holder, &holder_name, self.lock_now());
                    }
                    // The legacy style repair carries the base CellStyle only. A stale
                    // coordinate write may need the host's explicit/inherited style,
                    // theme, pattern or quote prefix as well.
                    let axis_limit = holder == 0 && matches!(holder_name.as_str(),
                        protected_axis::LIMIT_MESSAGE | protected_axis::STYLE_LIMIT_MESSAGE);
                    let refresh_shift_styles = (holder == 0 && !revert_styles.is_empty())
                        || ((revert_axis_styles.is_some() || axis_limit)
                            && self.net.as_ref().is_some_and(|n| !n.hosting)
                            && self.wb.sheets.get(sheet).is_some_and(|s| s.protection.as_ref().is_some_and(|p| p.sheet)));
                    if sheet < self.wb.sheets.len() {
                        let hosting = self.net.as_ref().is_some_and(|n| n.hosting);
                        let shared_cells_only = !hosting
                            && self.tasks.saving.is_none()
                            && self.only_shared_cell_edits();
                        let (row_styles_ok_before, col_styles_ok_before) =
                            crate::collab_session::sheet_axis_styles_covered(
                                self.doc_uid,
                                &self.wb.sheets[sheet],
                                &self.doc.collab,
                            );
                        let mut seeds = Vec::new();
                        for (r, c, auth_op) in revert_ops {
                            if let Some(peer) = self.doc.collab.peer.as_mut() {
                                // Entered again after the refused write, and the host has yet
                                // to decide about that one.
                                if peer.cells.get(&(sheet, r, c)).is_some_and(|op| {
                                    op.site == peer.site && op.ts > refused_through
                                }) {
                                    continue;
                                }
                                peer.force_cell(sheet, r, c, auth_op);
                            }
                            seeds.push((sheet, r, c));
                        }
                        if !seeds.is_empty() {
                            if let Some(peer) = self.doc.collab.peer.as_ref() {
                                peer.apply_list_to_workbook(&mut self.wb, &seeds);
                            }
                            crate::recalc_sched::update_dependencies_batch(self, &seeds);
                            if self.doc.calc.deps_built && self.flush_pending_dep_updates() {
                                sheetcore::formula::recalc_dirty(&mut self.wb, &self.doc.calc.deps, &seeds);
                            } else {
                                self.tasks.dirty_recalc_seeds.extend(seeds.iter().copied());
                                self.wb.calc_pending = true;
                                self.cancel_silent_recalc();
                            }
                        }
                        for (r, c, auth_style) in revert_styles {
                            let sid = match auth_style {
                                Some(st) => self.wb.styles.intern(st),
                                None => 0,
                            };
                            self.wb.sheet_mut(sheet).set_style(r, c, sid);
                        }
                        if let Some(axis_patch) = revert_axis_styles {
                            for (r, auth_style) in axis_patch.rows {
                                let sid = match auth_style {
                                    Some(st) => self.wb.styles.intern(st),
                                    None => 0,
                                };
                                self.wb.sheet_mut(sheet).set_row_style(r, sid);
                            }
                            for (c, auth_style) in axis_patch.cols {
                                let sid = match auth_style {
                                    Some(st) => self.wb.styles.intern(st),
                                    None => 0,
                                };
                                self.wb.sheet_mut(sheet).set_col_style(c, sid);
                            }
                        }
                        if let Some((r1, c1, r2, c2, on)) = revert_merge {
                            let sh = self.wb.sheet_mut(sheet);
                            let pending = &mut self.doc.collab.shift_intro.unconfirmed_merges;
                            if let Some(i) = pending.iter().position(|&item| item == (sh.identity, (r1,c1,r2,c2), !on)) {
                                pending.remove(i);
                            }
                            let rev = sh.merges_revision();
                            if on {
                                sh.merge_range(r1, c1, r2, c2);
                            } else {
                                sh.unmerge_range(r1, c1, r2, c2);
                            }
                            merged_result_changed = rev != sh.merges_revision()
                                && crate::tx_exec::merge_needs_calculation(
                                    &self.wb,
                                    &self.doc.calc,
                                    [(sheet, (r1, c1, r2, c2))],
                                );
                        }
                        self.doc_gen = self.doc_gen.wrapping_add(1);
                        if !hosting {
                            crate::collab_session::mark_sheet_axis_styles_synced(
                                self.doc_uid,
                                &self.wb.sheets[sheet],
                                &mut self.doc.collab,
                                row_styles_ok_before,
                                col_styles_ok_before,
                            );
                            if shared_cells_only {
                                crate::collab_session::preserve_shared_cell_generation(
                                    self.doc_uid,
                                    self.doc_gen,
                                    &mut self.doc.collab,
                                );
                            }
                        }
                    }
                    if refresh_shift_styles && let Some(net) = &self.net {
                        net.request_snapshot_resync();
                    }
                    if let Some(net) = self.net.as_ref() {
                        self.doc
                            .collab
                            .outbox
                            .acknowledge_deny_count(net.write_deny_count());
                    }
                    if resent {
                        continue;
                    }
                    self.status = if axis_limit {
                        holder_name
                    } else if holder == 0 && holder_name == net::STALE_WRITE_MESSAGE {
                        format!("{}：{holder_name}", cell_name(row, col))
                    } else if holder == 0 {
                        format!("工作表坐标已变更，对 {} 旧位置的修改已撤回", cell_name(row, col))
                    } else {
                        format!("{holder_name} 正在编辑 {}，冲突修改已被主持人驳回并回滚", cell_name(row, col))
                    };
                }
                net::NetEvent::RefusedThrough { ts } => {
                    if let Some(peer) = self.doc.collab.peer.as_mut() {
                        peer.clock = peer.clock.max(ts);
                    }
                }
                crate::net::NetEvent::LockRelease { site, sheet, row, col } => {
                    self.doc.collab.locks.release(sheet, row, col, site);
                    let my_site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
                    if site == my_site {
                        self.doc.collab.my_lock = None;
                    }
                }
                net::NetEvent::Connected => {
                    eprintln!("[net] connected");
                    // Connected and Welcome can now straddle two UI frames.
                    // Keep edits gated until the matching snapshot is installed.
                    self.suspend_joined_guest();
                    self.doc.collab.room_lost = false;
                    self.doc.collab.host_closed_gracefully = false;
                    self.doc.collab.closed_host_session = None;
                    self.doc.collab.urgent_failover = false;
                    self.doc.collab.failover_retry_at = None;
                    self.clear_notice_tag("collab_lost");
                    self.status = "已连接".into();
                }
                net::NetEvent::Welcome { room_id: new_room, peers, delta_sync, clock } => {
                    if let Some(n) = self.net.as_mut() {
                        n.takeover.replacing_connection = false;
                        n.takeover.reconnecting_guest = None;
                    }
                    self.doc.collab.guest_rejoin = None;
                    // Capture the clean local file before the first incoming snapshot
                    // can overlay unsaved changes from the room.
                    if !self.wb.dirty && self.is_shared_client_source()
                        && self.doc.collab.shift_intro.room_id.is_empty()
                        && let Some(n) = self.net.as_mut()
                    {
                        n.remember_saved_inputs(&self.wb);
                    }
                    // Changing sites clears the old history. Keep it until the host and room are verified.
                    if let Some(peer) = self.doc.collab.peer.as_ref() {
                        self.undo.set_site(peer.site);
                    }
                    if self
                        .workspace.pending_home_join_doc
                        .is_some_and(|(uid, _, _)| uid == self.doc_uid)
                    {
                        self.workspace.pending_home_join_doc = None;
                        if !self.workspace.polling_parked_collab {
                            self.workspace.has_open_workbook = true;
                            self.workspace.show_start = false;
                            self.dialogs.collab_chart_app.members_open = false;
                        }
                    }
                    self.dialogs.collab_chart_app.members_join_error = None;
                    self.clear_notice_tag("collab_join_denied");
                    self.doc.collab.join_backoff = None;
                    self.doc.collab.host_resume = None;
                    self.clear_notice_tag("collab_lease_lost");
                    let was_in_snapshot = self.doc.collab.in_snapshot;
                    let prev_coord = self.current_outbox_coord();
                    // 握手完成前发出去的光标会被丢掉；清一下，下一帧重发。
                    self.doc.collab.last_cursor = None;
                    self.doc.collab.locks = sheetcore::sync::LockTable::default();
                    self.doc.collab.remote.clear();
                    self.doc.collab.my_lock = None;
                    self.doc.collab.requested_lock = None;
                    self.doc.collab.pending_edit = None;
                    let same_room = !new_room.is_empty() && prev_coord.room_id == new_room;
                    self.begin_snapshot_reception(delta_sync);
                    // Everything this member changed is known to the room or queued for it.
                    if self.wb.dirty
                        && (self.only_shared_cell_edits()
                            || self.doc.collab.outbox.has_staged_coverage(self.doc_uid, self.doc_gen)
                            || self.doc.collab.outbox.has_offline_coverage(self.doc_uid, self.doc_gen))
                    {
                        self.doc.collab.outbox.stage_offline_coverage(self.doc_uid, self.doc_gen);
                    }
                    // 重连：必须在重置 shift_intro.applied_seq 和 structure_seen 之前按旧坐标纪元暂存未确认编辑，
                    // 快照落定后再按统一坐标纪元校验并决定补发或取消。
                    if !was_in_snapshot {
                        self.release_held_replay();
                        self.stash_own_ops_for_rejoin_at(prev_coord.clone());
                    }
                    if let Some(net) = self.net.as_ref().filter(|net| !net.hosting) {
                        self.recover_unsent_guest_edits(&net.outbox_session_id(), &prev_coord);
                    }
                    let wb_matched_epoch = self.workspace.polling_parked_collab
                        || self.workspace.wb_epoch == self.doc.collab.history_last_epoch;
                    crate::collab_session::drop_pending_pivots(&mut self.doc.collab, false);
                    let lost_pivot = self.doc.collab.shift_intro.lost_pivot_generation;
                    self.doc.collab.shift_intro.begin_welcome(new_room);
                    // The full snapshot replaces the lost pivot edit, the only one the room lacked.
                    if !delta_sync && same_room && lost_pivot == Some((self.doc_uid, self.doc_gen)) {
                        self.doc.collab.shared_cell_generation = lost_pivot;
                    }
                    if let Some(net) = self.net.as_ref() {
                        self.doc
                            .collab
                            .media
                            .set_conn_gen(net.connection_generation(), net.supports_media_channel());
                    }
                    if !delta_sync {
                        self.doc.collab.struct_history.clear();
                        self.doc.collab.history_planted = 0;
                        self.doc.collab.history_last_epoch = self.workspace.wb_epoch;
                        if !was_in_snapshot && same_room && wb_matched_epoch {
                            self.doc.collab.shift_intro.baseline_struct_rev = prev_coord.epoch.struct_rev;
                        }
                    }
                    if let Some(net) = &self.net {
                        net.finish_unconfirmed_axis_structure();
                        net.reset_coord_epoch();
                        if !same_room || !delta_sync {
                            net.clear_local_sort_ranges();
                        }
                        for ts in net.discard_pending_sorts() { self.undo.reject_sort(ts); }
                    }
                    if !delta_sync {
                        self.discard_superseded_pivot_refreshes();
                        // Incoming stores may reuse the exact revision numbers
                        // of the previous document. Discard outstanding receipts
                        // before any replacement, even on a parked tab.
                        self.cancel_silent_recalc();
                        if let Some(rx) = self.doc.calc.bg_deps_rx.take() {
                            crate::recalc_sched::dispose_large_value(rx);
                        }
                        self.doc.calc.pending_dep_updates.clear();
                        self.doc.calc.bg_recalc_concurrent_edits.clear();
                        self.doc.calc.deps_built = false;
                        self.tasks.structural_recalc = None;
                        self.tasks.dirty_recalc_seeds.clear();
                        for sh in &mut self.wb.sheets {
                            sh.clear();
                        }
                    }
                    self.on_collab_session_boundary_changed(if delta_sync {
                        "协作会话正在重连增量同步，当前 AI 会话已重置。"
                    } else {
                        "协作会话正在同步全量快照，当前 AI 会话已重置。"
                    });
                    if let Some(peer) = self.doc.collab.peer.as_mut() {
                        if peer.cells.keys().len() >= 4096 || peer.cells.baseline().is_some() {
                            crate::recalc_sched::dispose_large_value(std::mem::take(&mut peer.cells));
                        } else {
                            peer.cells.clear();
                        }
                        peer.clock = if !same_room && !delta_sync { clock } else { peer.clock.max(clock) };
                        if !delta_sync {
                            // A full introduction replaces the working copy. Only operations
                            // actually replayed below can raise this snapshot's save floor.
                            self.doc.collab.shift_intro.rejoin_save_clock =
                                (peer.clock > clock).then_some((peer.clock, clock));
                        }
                    }
                    let me = self.doc.collab.peer.as_ref().map(|p| p.site).unwrap_or(0);
                    self.doc.collab.peers_list = peers
                        .into_iter()
                        .filter(|(s, _, _)| *s != me)
                        .collect();
                    let my_name = self.app.my_name.clone();
                    self.doc.collab.peers_list.push((me, my_name.clone(), (me % 7) as u8));
                    if let Ok(kp) = self.ensure_audit_keypair() {
                        if let Some(net) = self.net.as_ref() {
                            net.announce_audit_identity(&my_name, &kp);
                        }
                        self.doc.audit.audit_state.peer_identities.insert(
                            me,
                            audit_store::current_author(&my_name, &kp),
                        );
                    }
                    self.status = format!("已加入，在线 {} 人", self.doc.collab.peers_list.len());
                }
                net::NetEvent::CaptureDeltaBase(reply) => {
                    if self.doc.collab.in_snapshot && self.doc.collab.snapshot_is_delta {
                        let _ = reply.send(sheetcore::sync::DeltaBase::capture(&self.wb));
                    }
                }
                net::NetEvent::SnapshotDone
                | net::NetEvent::PreparedSnapshotDone(_)
                | net::NetEvent::DeltaSnapshotDone(_) => {
                    // 先复位，确保即使下面请求重新同步，下一事件仍按原帧预算派发。
                    replaying_intro = false;
                    let (full_snapshot, prepared) = match e {
                        net::NetEvent::PreparedSnapshotDone(snap) => (Some(snap), None),
                        net::NetEvent::DeltaSnapshotDone(delta) => (None, Some(delta)),
                        _ => (None, None),
                    };
                    let shared_cells_only = self.only_shared_cell_edits()
                        || self.doc.collab.outbox.has_offline_coverage(self.doc_uid, self.doc_gen);
                    let was_dirty_before_snapshot = self.wb.dirty;
                    self.doc.collab.in_snapshot = false;
                    self.doc.collab.joined_doc = true;
                    self.doc.collab.awaiting_initial_discovery = false;
                    self.clear_notice_tag("collab_fw_blocked");
                    self.clear_notice_tag("collab_join_blocked_dirty");
                    self.clear_notice_tag("collab_join_denied");
                    self.doc.collab.join_backoff = None;
                    self.doc.collab.host_resume = None;
                    self.clear_notice_tag("collab_lease_lost");
                    self.doc.calc.deps_pending = false;
                    let pending_overlay = self.doc.collab.shift_intro.overlay.take();
                    let has_full_overlay = pending_overlay
                        .as_ref()
                        .is_some_and(|(_, ov)| ov.is_full_state());
                    // 权威快照落定单一边界：
                    // 1) 若收到旧版 host 的空 overlay 或 format_version==0 部分 overlay，先在旧基线上
                    //    以 structure-only 重放未套用的 StructuralHistory，再装入当前单元格和部分 overlay，
                    //    避免 clear_orphan_spill_tails 伤及新单元格，并保留旧版 overlay 未覆盖的表格/布局偏移。
                    // 2) 若收到新版 format_version>=1 权威 TxOverlay（已完整覆盖全部 16 类 CoordParticipant），
                    //    直接装入当前单元格与完整 overlay，并将 StructuralHistory 整体退休，避免 sync_history 二次偏移。
                    let mut legacy_struct_start = self.doc.collab.struct_history.len();
                    if !self.doc.collab.snapshot_is_delta && !self.doc.collab.struct_history.is_empty() {
                        if self.workspace.wb_epoch != self.doc.collab.history_last_epoch {
                            self.doc.collab.history_planted = 0;
                            self.doc.collab.history_last_epoch = self.workspace.wb_epoch;
                        }
                        let baseline_skip = self
                            .doc.collab.shift_intro
                            .baseline_struct_rev
                            .min(self.doc.collab.struct_history.len());
                        legacy_struct_start = self.doc.collab.history_planted.max(baseline_skip);
                    }
                    if !self.doc.collab.snapshot_is_delta && !has_full_overlay && !self.doc.collab.struct_history.is_empty() {
                        let start = legacy_struct_start;
                        if start < self.doc.collab.struct_history.len() {
                            let items: Vec<(usize, sheetcore::structural::Structural)> =
                                self.doc.collab.struct_history[start..].to_vec();
                            for (sheet, op) in &items {
                                self.wb.replay_snapshot_structure(*sheet, op);
                            }
                        }
                    }
                    let adopt_host_sheets = !self.doc.collab.snapshot_is_delta && self.wb.path.is_none();
                    let was_clean_remote_book = adopt_host_sheets
                        && !self.wb.dirty
                        && self.doc.collab.rejoin_outbox.is_none()
                        && !self.has_doc_rejoin_pivot_outbox();
                    let prev_sheet_id = self.wb.sheets.get(self.sheet_idx).map(|s| s.identity);
                    let pre_reconcile_wb_pages: Vec<sheetcore::Sheet> =
                        if !self.doc.collab.snapshot_is_delta {
                            self.wb
                                .sheets
                                .iter()
                                .filter(|sh| !sh.is_empty() || !sh.styles.is_empty())
                                .map(sheetcore::Sheet::search_snapshot)
                                .collect()
                        } else {
                            Vec::new()
                        };
                    if !self.doc.collab.snapshot_is_delta
                        && let Some((_, ref overlay)) = pending_overlay
                    {
                        let preserve_local_extras = self.wb.path.is_some();
                        let _ = overlay.reconcile_sheets(&mut self.wb, preserve_local_extras);
                        if !self.wb.sheets.is_empty() && self.sheet_idx >= self.wb.sheets.len() {
                            self.sheet_idx = self.wb.sheets.len() - 1;
                        }
                    }
                    fn resolve_axis_style_spans(
                        styles: &sheetcore::style::StyleTable,
                        axis: &sheetcore::layout::AxisStyles,
                    ) -> Vec<(u32, u32, sheetcore::style::CellStyle)> {
                        let mut out: Vec<(u32, u32, sheetcore::style::CellStyle)> = Vec::new();
                        for span in axis.spans() {
                            if span.style_id == 0 {
                                continue;
                            }
                            let st = styles.get(span.style_id);
                            if let Some(last) = out.last_mut()
                                && last.1.saturating_add(1) == span.start
                                && last.2 == *st
                            {
                                last.1 = span.end;
                            } else {
                                out.push((span.start, span.end, st.clone()));
                            }
                        }
                        out
                    }
                    let pre_snap_axis_styles: std::collections::HashMap<
                        String,
                        (
                            bool,
                            bool,
                            Vec<(u32, u32, sheetcore::style::CellStyle)>,
                            Vec<(u32, u32, sheetcore::style::CellStyle)>,
                        ),
                    > = if pending_overlay.is_some() {
                        let styles = &self.wb.styles;
                        self.wb
                            .sheets
                            .iter()
                            .filter(|s| !s.col_styles_dirty || !s.row_styles_dirty)
                            .map(|s| {
                                (
                                    s.name.clone(),
                                    (
                                        s.col_styles_dirty,
                                        s.row_styles_dirty,
                                        if s.col_styles_dirty {
                                            Vec::new()
                                        } else {
                                            resolve_axis_style_spans(styles, &s.col_styles)
                                        },
                                        if s.row_styles_dirty {
                                            Vec::new()
                                        } else {
                                            resolve_axis_style_spans(styles, &s.row_styles)
                                        },
                                    ),
                                )
                            })
                            .collect()
                    } else {
                        std::collections::HashMap::new()
                    };
                    if !self.doc.collab.snapshot_is_delta {
                        if let Some(snap) = full_snapshot {
                            snap.install(&mut self.wb, self.doc.collab.peer.as_mut());
                        } else if let Some(peer) = self.doc.collab.peer.as_ref() {
                            peer.apply_all_to_workbook(&mut self.wb);
                        }
                    }
                    if !pre_reconcile_wb_pages.is_empty() {
                        crate::recalc_sched::dispose_large_value(pre_reconcile_wb_pages);
                    }
                    let pre_snap_shared_only = !adopt_host_sheets
                        && self.net.as_ref().is_some_and(|n| !n.hosting)
                        && self.only_shared_cell_edits();
                    let pre_overlay_cov = (!adopt_host_sheets
                        && self.net.as_ref().is_some_and(|n| !n.hosting))
                        .then(|| self.capture_pre_structural_coverage());
                    let mut overlay_needs_full_recalc = false;
                    let mut overlay_applied = false;
                    if let Some((seq, overlay)) = pending_overlay {
                        let names_before = self.wb.names.clone();
                        let tables_before: Vec<_> = self
                            .wb
                            .sheets
                            .iter()
                            .map(|s| {
                                (
                                    s.tables.clone(),
                                    s.arrays.clone(),
                                    s.spilled.clone(),
                                    s.filter.clone(),
                                    s.hidden_rows.clone(),
                                )
                            })
                            .collect();
                        let all_sheets: Vec<usize> = (0..self.wb.sheets.len()).collect();
                        let canvas_guard = self.capture_canvas_ui_before_remote_mutation(
                            &all_sheets,
                            true,
                            true,
                            true,
                        );
                        let pre_overlay_disk_parts: std::collections::HashSet<String> =
                            if !adopt_host_sheets && self.wb.path.is_some() {
                                self.wb
                                    .sheets
                                    .iter()
                                    .flat_map(|s| s.pictures.iter())
                                    .filter(|p| p.data.is_none())
                                    .map(|p| p.part.clone())
                                    .collect()
                            } else {
                                std::collections::HashSet::new()
                            };
                        let applied = if adopt_host_sheets {
                            overlay.apply_to_adopting_sheets(&mut self.wb)
                        } else {
                            overlay.apply_to(&mut self.wb)
                        };
                        if applied {
                            overlay_applied = true;
                            if !adopt_host_sheets && self.wb.biff8_source.is_some() {
                                if let Some(host_biff8_digest) = overlay.biff8_source() {
                                    self.doc.collab.wb_base_hash = hex::encode(host_biff8_digest);
                                    self.tasks.base_hash_rx = None;
                                } else if has_full_overlay && !self.doc.collab.snapshot_is_delta
                                    && legacy_struct_start < self.doc.collab.struct_history.len()
                                {
                                    // Full overlays supply pivot shifts but older hosts omit the
                                    // BIFF8 journal. Partial v0 snapshots already replayed both above.
                                    let sheet_count = self.wb.sheets.len();
                                    let ops = self.doc.collab.struct_history[legacy_struct_start..].iter()
                                        .filter(|(sheet, _)| *sheet < sheet_count)
                                        .filter_map(|(sheet, op)| sheetcore::structural::biff8_row_op(*sheet, op));
                                    self.wb.biff8_row_ops.extend(ops);
                                }
                            } else if !adopt_host_sheets
                                && self.is_shared_client_source()
                                && let Some(host_ooxml_digest) = overlay.ooxml_source()
                            {
                                if self.wb.rebase_shared_ooxml_disk_base(host_ooxml_digest, None) {
                                    self.doc.collab.pending_ooxml = None;
                                    self.doc.collab.wb_base_hash = hex::encode(host_ooxml_digest);
                                    self.tasks.base_hash_rx = None;
                                } else if self.wb.shared_disk_digest_for_current_path()
                                    == Some(host_ooxml_digest)
                                {
                                    self.doc.collab.pending_ooxml = None;
                                    if self.doc.collab.wb_base_hash.is_empty() {
                                        self.doc.collab.wb_base_hash = hex::encode(host_ooxml_digest);
                                    }
                                    self.tasks.base_hash_rx = None;
                                }
                                if !self.doc.collab.snapshot_is_delta
                                    && !was_dirty_before_snapshot
                                    && overlay.host_clean() == Some(true)
                                    && self.doc.collab.rejoin_outbox.is_none()
                                    && !self.has_doc_rejoin_pivot_outbox()
                                    && self.wb.shared_disk_digest_for_current_path()
                                        == Some(host_ooxml_digest)
                                {
                                    self.wb.clear_clean_snapshot_dirty_flags();
                                }
                            }
                            if !pre_snap_axis_styles.is_empty() {
                                let styles = &self.wb.styles;
                                for sh in &mut self.wb.sheets {
                                    if let Some((was_col_dirty, was_row_dirty, old_cols, old_rows)) =
                                        pre_snap_axis_styles.get(&sh.name)
                                    {
                                        if !*was_col_dirty
                                            && sh.col_styles_dirty
                                            && resolve_axis_style_spans(styles, &sh.col_styles) == *old_cols
                                        {
                                            sh.col_styles_dirty = false;
                                        }
                                        if !*was_row_dirty
                                            && sh.row_styles_dirty
                                            && resolve_axis_style_spans(styles, &sh.row_styles) == *old_rows
                                        {
                                            sh.row_styles_dirty = false;
                                        }
                                    }
                                }
                            }
                            self.doc.calc.manual_calc = self.wb.calc_manual;
                            if let Some(pre_cov) = pre_overlay_cov {
                                self.record_post_sheet_tab_coverage(pre_cov);
                            }
                            if overlay.has_pivot_models() {
                                self.discard_superseded_pivot_refreshes();
                                let d = pivots_digest_fast(&self.wb);
                                self.doc.collab.shift_intro.synced_pivots_digest = Some(d);
                                self.doc.collab.shift_intro.last_known_pivots_digest = Some(d);
                                self.sync_pivot_auto_refresh_markers();
                            }
                            for si in 0..self.wb.sheets.len() {
                                if self.wb.sheets[si].layout_dirty {
                                    self.mark_sheet_layout_synced(si, true);
                                }
                                if self.wb.sheets[si].tables_dirty
                                    || self.wb.sheets[si].filter_dirty
                                    || !self.wb.sheets[si].tables.is_empty()
                                    || self.wb.sheets[si].filter.is_some()
                                    || !self.wb.sheets[si].hidden_rows.is_empty()
                                {
                                    let sh = &self.wb.sheets[si];
                                    self.doc.collab.synced_tables.insert(
                                        (self.doc_uid, sh.identity),
                                        (
                                            sh.tables.clone(),
                                            sh.filter.clone(),
                                            sh.hidden_rows.clone(),
                                        ),
                                    );
                                }
                                if self.wb.sheets[si].dv_dirty {
                                    let sh = &self.wb.sheets[si];
                                    self.doc.collab.synced_validations.insert(
                                        (self.doc_uid, sh.identity),
                                        sh.dv.clone(),
                                    );
                                }
                                if self.wb.sheets[si].cf_dirty {
                                    let sh = &self.wb.sheets[si];
                                    self.doc.collab.synced_cf.insert(
                                        (self.doc_uid, sh.identity),
                                        sh.cf.clone(),
                                    );
                                }
                            }
                            let skipped_pics = overlay.skipped_pictures();
                            if overlay.uses_media_channel() {
                                self.reconcile_guest_media_manifest(
                                    &overlay,
                                    adopt_host_sheets,
                                    &pre_overlay_disk_parts,
                                    budget.map(|(ctx, _)| ctx),
                                );
                                if skipped_pics > 0 {
                                    self.set_notice(NoticeBanner {
                                        level: NoticeLevel::Warn,
                                        title: "部分图片未能同步".into(),
                                        detail: format!(
                                            "有 {skipped_pics} 张图片因超出单图 64 MB 同步上限或原图不可读而跳过；当前另存副本将不包含这些图片。"
                                        ),
                                        actions: Vec::new(),
                                        tag: Some("collab_skipped_pictures"),
                                        target_doc_uid: Some(self.doc_uid),
                                    });
                                } else {
                                    self.clear_notice_tag("collab_skipped_pictures");
                                }
                            } else {
                                self.doc.collab.media.clear();
                                if adopt_host_sheets && skipped_pics > 0 {
                                    self.set_notice(NoticeBanner {
                                        level: NoticeLevel::Warn,
                                        title: "部分图片未随本次共享同步".into(),
                                        detail: format!(
                                            "有 {skipped_pics} 张图片因超出单图 8 MB / 总计 24 MB 同步上限或原图不可读而跳过；当前另存副本将不包含这些图片。"
                                        ),
                                        actions: Vec::new(),
                                        tag: Some("collab_skipped_pictures"),
                                        target_doc_uid: Some(self.doc_uid),
                                    });
                                }
                            }
                            let overlay_charts = overlay.chart_ref_count();
                            let local_charts: usize =
                                self.wb.sheets.iter().map(|s| s.charts.len()).sum();
                            if adopt_host_sheets && overlay_charts > local_charts {
                                let missing_charts = overlay_charts - local_charts;
                                self.set_notice(NoticeBanner {
                                    level: NoticeLevel::Warn,
                                    title: "常规图表未随邀请码快照同步".into(),
                                    detail: format!(
                                        "主持人工作簿中有 {missing_charts} 张图表未随邀请码快照传输，当前视图及「另存为」副本将不包含这些图表；如需查看或保留完整图表，请直接打开共享原文件。"
                                    ),
                                    actions: Vec::new(),
                                    tag: Some("collab_skipped_charts"),
                                    target_doc_uid: Some(self.doc_uid),
                                });
                            }
                            if adopt_host_sheets {
                                let target_idx = if self.sheet_idx < self.wb.sheets.len()
                                    && !self.wb.sheets[self.sheet_idx].hidden
                                {
                                    self.sheet_idx
                                } else {
                                    self.wb
                                        .sheets
                                        .iter()
                                        .position(|s| !s.hidden)
                                        .unwrap_or(0)
                                };
                                self.doc.view.sheet_views.clear();
                                self.load_sheet_view(target_idx);
                                if was_clean_remote_book {
                                    self.wb.dirty = false;
                                }
                            } else if !self.wb.sheets.is_empty() {
                                let resolved = prev_sheet_id
                                    .and_then(|id| {
                                        self.wb.sheets.iter().position(|s| s.identity == id)
                                    })
                                    .filter(|&i| !self.wb.sheets[i].hidden);
                                if let Some(new_idx) = resolved {
                                    self.sheet_idx = new_idx;
                                } else {
                                    let target_idx = self
                                        .wb
                                        .sheets
                                        .iter()
                                        .position(|s| !s.hidden)
                                        .unwrap_or(0);
                                    self.drop_merge_confirmation();
                                    self.load_sheet_view(target_idx);
                                }
                            }
                            overlay_needs_full_recalc = self.wb.names != names_before
                                || self.wb.sheets.len() != tables_before.len()
                                || self.wb.sheets.iter().zip(&tables_before).any(
                                    |(s, (tables, arrays, spilled, filter, hidden_rows))| {
                                        s.tables != *tables
                                            || s.arrays != *arrays
                                            || s.spilled != *spilled
                                            || s.filter != *filter
                                            || s.hidden_rows != *hidden_rows
                                    },
                                );
                            self.doc.collab.shift_intro.applied_seq = seq;
                            if let Some(net) = &self.net {
                                net.set_shift_seq(seq);
                                net.ack_cell_shift(seq);
                            }
                            self.reconcile_canvas_ui_after_remote_mutation(
                                canvas_guard,
                                None,
                                true,
                                false,
                            );
                        } else {
                            self.reconcile_canvas_ui_after_remote_mutation(
                                canvas_guard,
                                None,
                                true,
                                false,
                            );
                            eprintln!(
                                "[net] CellShiftOverlay apply failed (adopt_sheets={adopt_host_sheets}, local_sheets={}), requesting resync",
                                self.wb.sheets.len()
                            );
                            self.retire_struct_history();
                            self.doc.collab.shift_intro.baseline_struct_rev = 0;
                            self.resync_room_cell_shift();
                            continue;
                        }
                    }
                    self.retire_struct_history();
                    self.doc.collab.shift_intro.baseline_struct_rev = 0;
                    {
                        let (links, removed) = self.wb.capture_external_links();
                        self.doc.collab.synced_external_links = Some((self.doc_uid, links, removed));
                        self.doc.collab.synced_external_sources =
                            Some((self.doc_uid, self.wb.capture_external_sources()));
                        for sh in &self.wb.sheets {
                            self.doc
                                .collab
                                .synced_structural_meta
                                .entry((self.doc_uid, sh.identity))
                                .or_default()
                                .arrays = Some(sh.arrays.clone());
                        }
                    }
                    self.doc.collab.urgent_failover = false;
                    self.doc.collab.failover_retry_at = None;
                    if self.workspace.polling_parked_collab {
                        self.doc.calc.last_seen_coord_epoch = self.wb.coord_epoch();
                    } else if !self.sync_coord_epoch_side_effects() && overlay_applied {
                        self.invalidate_render_and_layout_caches();
                        self.clear_transient_pivot_popups();
                    }
                    if self.doc.collab.snapshot_is_delta {
                        let delta_keys = if let Some(peer) = self.doc.collab.peer.as_mut() {
                            let (keys, old_pages) = self.wb.install_collab_delta(peer, prepared);
                            if keys.len() >= 4096 {
                                crate::recalc_sched::dispose_large_value(old_pages);
                            }
                            keys
                        } else {
                            Vec::new()
                        };
                        if !delta_keys.is_empty() {
                            if overlay_needs_full_recalc {
                                self.wb.calc_manual |= self.doc.calc.manual_calc;
                                self.recalc_all_and_deps_adaptive();
                            } else {
                                if let Some((_, deadline)) = budget {
                                    self.fast_recalc_cells_with_deadline(&delta_keys, *deadline, false, false);
                                } else {
                                    self.fast_recalc_cells(&delta_keys);
                                }
                            }
                            self.wb.dirty = true;
                            if pre_snap_shared_only {
                                self.doc.collab.shared_cell_generation =
                                    Some((self.doc_uid, self.doc_gen));
                            }
                        } else if overlay_needs_full_recalc {
                            self.wb.calc_manual |= self.doc.calc.manual_calc;
                            self.recalc_all_and_deps_adaptive();
                        } else {
                            self.ensure_deps_ready_or_bg();
                        }
                        if !self.wb.pivots.is_empty() && (overlay_applied || !delta_keys.is_empty()) {
                            sheetcore::pivot_sync::rehydrate_workbook_pivots(&mut self.wb);
                            if overlay_applied {
                                self.sync_pivot_auto_refresh_markers();
                            }
                        }
                        self.doc_gen = self.doc_gen.wrapping_add(1);
                    } else {
                        self.doc_gen = self.doc_gen.wrapping_add(1);
                        let total_cells: usize = self.wb.sheets.iter().map(|s| s.len()).sum();
                        let total_formulas: usize = self
                            .wb
                            .sheets
                            .iter()
                            .map(|s| s.formula_count())
                            .sum();
                        if total_formulas == 0 {
                            self.set_deps(sheetcore::formula::deps::Deps::empty().into());
                            self.doc.calc.deps_built = true;
                            self.doc.calc.bg_deps_rx = None;
                        } else if self.doc.calc.manual_calc || self.wb.calc_manual {
                            // 宿主处于手动计算模式：保留快照中宿主已缓存的公式结果，严禁入房私自重算导致房主与访客金额不一致
                            if total_cells <= 1_200 && total_formulas <= 600 {
                                self.set_deps(sheetcore::formula::deps::Deps::build(&self.wb).into());
                                self.doc.calc.deps_built = true;
                                self.doc.calc.bg_deps_rx = None;
                            } else {
                                self.doc.calc.deps_built = false;
                                self.ensure_deps_ready_or_bg();
                            }
                        } else if total_cells <= 1_200 && total_formulas <= 600 {
                            sheetcore::formula::recalc_all(&mut self.wb);
                            self.set_deps(sheetcore::formula::deps::Deps::build_after_recalc(&self.wb).into());
                            self.doc.calc.deps_built = true;
                            self.doc.calc.bg_deps_rx = None;
                        } else {
                            self.doc.calc.deps_built = false;
                            self.ensure_deps_ready_or_bg();
                        }
                    }
                    if let Some((id, phase, patch)) = self.doc.collab.shift_intro.receipt.take() {
                        if let Some(net) = &self.net {
                            net.finish_structure();
                        }
                        self.finish_room_shift_history(id, phase, patch);
                    }
                    if let Some((id, phase, patch)) = self.doc.collab.shift_intro.room_tx_receipt.take() {
                        if let Some(net) = &self.net {
                            net.finish_structure();
                        }
                        if matches!(phase, sheetcore::sync::CellShiftPhase::Forward)
                            && matches!(*patch, sheetcore::tx::RoomTxPatch::SheetTab(_))
                            && self
                                .doc
                                .collab
                                .pending_transfer_move
                                .as_ref()
                                .is_some_and(|p| p.tx_id == id)
                        {
                            self.doc.collab.completed_transfer_move =
                                self.doc.collab.pending_transfer_move.take();
                        }
                        if matches!(*patch, sheetcore::tx::RoomTxPatch::DeleteRowIntervals(_))
                            || patch.as_delete_band_rows().is_some_and(|p| !p.is_reversible())
                        {
                            self.undo.clear();
                        } else {
                            self.finish_room_tx_history(
                                id,
                                phase,
                                std::sync::Arc::new(patch.to_tx_patch()),
                            );
                            if matches!(phase, sheetcore::sync::CellShiftPhase::Forward)
                                && !self.workspace.polling_parked_collab
                                && let sheetcore::tx::RoomTxPatch::AxisStructural(ap) = &*patch
                            {
                                let eff = ap.effective_structural(true);
                                self.ai_structural_reply(
                                    Some((ap.sheet(), &eff, self.undo.room_tx_undo_id(id))),
                                    None,
                                );
                            }
                        }
                    } else {
                        if !self.workspace.polling_parked_collab
                            && !self.net.as_ref().is_some_and(crate::net::Net::pending_structure)
                        {
                            self.ai_structural_reply(None, Some("重连后宿主未确认该结构操作"));
                        }
                        if let Some(pending) = self.doc.collab.pending_transfer_move.take() {
                            let verb = if pending.copy { "复制" } else { "移动" };
                            self.doc.collab.transfer_move_rejected = Some((
                                format!(
                                    "{verb}工作表「{}」到「{}」",
                                    pending.placed_name, pending.dst_title
                                ),
                                "重连后宿主未确认该工作表写入".into(),
                            ));
                        }
                    }
                    if self.doc.collab.snapshot_is_delta && self.has_doc_rejoin_pivot_outbox() {
                        // Offline pivot edits (including potential sheet insertions) must replay
                        // against a fresh full authoritative snapshot rather than an un-reconciled delta.
                        self.doc.collab.room_lost = true;
                        self.resync_room_cell_shift();
                        continue;
                    }
                    let stale_discarded = self.discard_stale_rejoin_outboxes();
                    if stale_discarded > 0 {
                        self.doc.collab.shift_intro.pending_cancelled_edits = self
                            .doc.collab.shift_intro
                            .pending_cancelled_edits
                            .saturating_add(stale_discarded);
                    }
                    let has_doc_rejoin_style_or_merge = self
                        .doc
                        .collab
                        .rejoin_style_outbox
                        .iter()
                        .any(|e| e.doc_uid == self.doc_uid)
                        || self
                            .doc
                            .collab
                            .rejoin_merge_outbox
                            .iter()
                            .any(|e| e.doc_uid == self.doc_uid);
                    let needs_delta_resync = self.doc.collab.snapshot_is_delta
                        && (stale_discarded > 0
                            || self.doc.collab.shift_intro.needs_delta_resync_for_stale
                            || has_doc_rejoin_style_or_merge);
                    if needs_delta_resync {
                        // Delta snapshots do not overwrite optimistic local writes at untouched
                        // coordinates (or local offline styles/merges). Force a full authoritative
                        // resync before replaying any remaining valid outbox edits.
                        self.doc.collab.shift_intro.needs_delta_resync_for_stale = false;
                        self.doc.collab.room_lost = true;
                        self.resync_room_cell_shift();
                        continue;
                    }
                    self.doc.collab.shift_intro.needs_delta_resync_for_stale = false;
                    if self.doc.collab.shift_intro.last_known_pivots_digest.is_none() {
                        self.doc.collab.shift_intro.last_known_pivots_digest =
                            Some(pivots_digest_fast(&self.wb));
                    }
                    self.replay_rejoin_outbox();
                    let cancelled = std::mem::take(&mut self.doc.collab.shift_intro.pending_cancelled_edits);
                    if cancelled > 0 {
                        let msg = self.format_cancelled_edits_status(cancelled);
                        self.set_status_warn(msg);
                        if self.doc.collab.cancelled_offline_drafts_dropped > 0 {
                            let retained = self.doc.collab.cancelled_offline_drafts.len();
                            let dropped = self.doc.collab.cancelled_offline_drafts_dropped;
                            self.set_notice(NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: "本地冲突草稿已达容量上限".into(),
                                detail: format!(
                                    "断线取消的编辑超出容量上限（{} 条），已保留 {retained} 条、已丢弃 {dropped} 条；请及时复制导出冲突草稿。",
                                    cell_shift::MAX_CANCELLED_OFFLINE_DRAFTS,
                                ),
                                actions: Vec::new(),
                                tag: Some("conflict_drafts_truncated"),
                                target_doc_uid: Some(self.doc_uid),
                            });
                        }
                    }
                    if shared_cells_only {
                        self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                    }
                    if let Some(net) = &self.net {
                        if !net.hosting {
                            net.announce_local_signed_update();
                        }
                    }
                }
                net::NetEvent::PeerJoined(site, name, color) => {
                    eprintln!("[net] peer joined: {name}#{site}");
                    self.doc.collab.fw_blocked_peer = None;
                    if let Some(p) = self.wb.path.clone() {
                        crate::bg_gate::spawn_named("cellan-collaboration-events", move || {
                            session_lock::clear_join_blocked_hint(&p);
                        });
                    }
                    self.doc.collab.peers_list.retain(|(s, _, _)| *s != site);
                    self.doc.collab.peers_list.push((site, name, color));
                    self.status = format!("在线 {} 人", self.doc.collab.peers_list.len());
                    if let Some(net) = &self.net {
                        if net.hosting {
                        // Freeze this room's setting when it gains its first peer. Changing the
                        // personal default in another tab must not change a live session.
                        if self.tasks.shared_autosave.is_none() {
                            self.tasks.shared_autosave = net.room_autosave();
                        }
                        net.announce_local_signed_update_to(site);
                            if let Some(hb) = self.doc.collab.host_heartbeat.as_ref() {
                                hb.trigger_now();
                            }
                        }
                    }
                }
                net::NetEvent::PeerRenamed(site, name) => {
                    eprintln!("[net] peer renamed: {name}#{site}");
                    if let Some(e) = self.doc.collab.peers_list.iter_mut().find(|e| e.0 == site) {
                        e.1 = name.clone();
                    } else {
                        self.doc.collab.peers_list.push((site, name.clone(), (site % 7) as u8));
                    }
                    if let Some(r) = self.doc.collab.remote.get_mut(&site) {
                        r.1 = name.clone();
                    }
                    self.doc.collab.locks.rename_site(site, &name);
                    let my_site = self.doc.collab.peer.as_ref().map(|p| p.site).unwrap_or(0);
                    if site == my_site {
                        if self.app.my_name != name {
                            self.app.my_name = name.clone();
                            self.doc.collab.last_cursor = None;
                        }
                    } else {
                        self.status = format!("{name} 更新了显示名称");
                    }
                }
                net::NetEvent::PeerLeft(site) => {
                    self.doc.collab.peers_list.retain(|(s, _, _)| *s != site);
                    self.doc.collab.remote.remove(&site);
                    self.doc.collab.peer_range_grants.retain(|&(s, _), _| s != site);
                    let held: Vec<(usize, u32, u32)> = self
                        .doc.collab.locks
                        .iter()
                        .filter(|(_, h)| h.site == site)
                        .map(|(k, _)| k)
                        .collect();
                    for (sh, r, c) in held {
                        self.doc.collab.locks.release(sh, r, c, site);
                    }
                    // 保留已收到的 `peer_attestations` 直到宿主完成本轮保存提交，
                    // 避免访客提交有效独立联署后正常离线导致宿主把有效联署删掉。
                    self.doc.audit.audit_state.peer_identities.remove(&site);
                    self.status = format!("成员离开，当前在线 {} 人", self.doc.collab.peers_list.len());
                    if self.net.as_ref().is_some_and(|n| n.hosting) {
                        if let Some(hb) = self.doc.collab.host_heartbeat.as_ref() {
                            hb.trigger_now();
                        }
                    }
                }
                net::NetEvent::Ops(ops) => {
                    let shared_cells_only = self.only_shared_cell_edits();
                    if debug_flags::is_set("SC_NET_LOG") {
                        eprintln!("[net] ops: {}", ops.len());
                    }
                    let hosting = self.net.as_ref().map(|n| n.hosting).unwrap_or(false);
                    let is_snapshot = !hosting && (self.doc.collab.in_snapshot || !self.doc.collab.joined_doc);
                    if !hosting && !self.doc.collab.joined_doc && !self.doc.collab.in_snapshot {
                        self.doc.collab.joined_doc = true;
                        for sh in &mut self.wb.sheets {
                            sh.clear();
                        }
                        if let Some(peer) = self.doc.collab.peer.as_mut() {
                            peer.cells.clear();
                        }
                    }
                    let mut touched: Vec<(usize, u32, u32)> = Vec::new();
                    let mut applied_ops: Vec<sheetcore::sync::Op> = Vec::new();
                    let mut before_ops: Vec<Option<sheetcore::model::Cell>> = Vec::new();
                    let mut rejected_protected: std::collections::BTreeMap<(usize, u32, u32), u64> =
                        std::collections::BTreeMap::new();
                    let want_rev = !is_snapshot && self.wb.path.is_some();
                    let mut group_key: Option<(u32, usize)> = None;
                    let mut group_sampled = 0usize;
                    let mut ops_iter = ops.into_iter();
                    while let Some(op) = ops_iter.next() {
                        let key = (op.sheet, op.row, op.col);
                        if hosting
                            && !is_snapshot
                            && op.sheet < self.wb.sheets.len()
                            && self.wb.sheets[op.sheet]
                                .protection
                                .as_ref()
                                .is_some_and(|p| p.sheet)
                            && self.cell_locked_for_site(op.site, op.sheet, op.row, op.col)
                        {
                            let entry = rejected_protected.entry(key).or_insert(0);
                            *entry = (*entry).max(op.ts);
                            continue;
                        }
                        if let Some(peer) = self.doc.collab.peer.as_mut() {
                            if is_snapshot {
                                if peer.apply(op) {
                                    touched.push(key);
                                }
                            } else if peer.apply(op.clone()) {
                                if let Some((_, required)) = &mut self.doc.collab.shift_intro.rejoin_save_clock {
                                    *required = (*required).max(op.ts);
                                }
                                let new_cell = sheetcore::model::Cell {
                                    value: sheetcore::model::Value::from(&op.value),
                                    formula: op.formula.clone(),
                                };
                                if let Some(sheet) = self.wb.sheets.get_mut(op.sheet) {
                                    // Peer::apply has advanced the clock. Do not turn
                                    // a blank input into deletion of a live spill cache.
                                    if sheet.is_redundant_spill_clear(op.row, op.col, &new_cell) {
                                        continue;
                                    }
                                    if want_rev {
                                        let cur = sheet.authored_input(op.row, op.col);
                                        let changed = match cur.as_deref() {
                                            Some(b) => {
                                                b.value != new_cell.value
                                                    || b.formula != new_cell.formula
                                            }
                                            None => !new_cell.is_blank(),
                                        };
                                        if changed {
                                            if group_key != Some((op.site, op.sheet)) {
                                                group_key = Some((op.site, op.sheet));
                                                group_sampled = 0;
                                            }
                                            let before =
                                                if group_sampled < sheetcore::revision::MAX_CELLS {
                                                    group_sampled += 1;
                                                    cur.map(|c| c.into_owned())
                                                } else {
                                                    None
                                                };
                                            before_ops.push(before);
                                            applied_ops.push(op);
                                        }
                                    }
                                    sheet.set(key.1, key.2, new_cell);
                                }
                                touched.push(key);
                            }
                        }
                    }
                    if !rejected_protected.is_empty() {
                        let mut revert_ops = Vec::with_capacity(rejected_protected.len());
                        if let Some(peer) = self.doc.collab.peer.as_mut() {
                            for ((sh, r, c), bad_ts) in rejected_protected {
                                peer.clock = peer.clock.max(bad_ts);
                                let auth_cell = self
                                    .wb
                                    .sheets
                                    .get(sh)
                                    .and_then(|s| s.authored_input(r, c))
                                    .map(|cell| cell.into_owned())
                                    .unwrap_or_default();
                                revert_ops.push(peer.local_set(sh, r, c, &auth_cell));
                            }
                        }
                        if !revert_ops.is_empty() {
                            if let Some(net) = self.net.as_ref() {
                                net.broadcast_ops(revert_ops.clone());
                            }
                            self.status = format!(
                                "已拦截访客对受保护锁定单元格的 {} 处修改并通知回滚",
                                revert_ops.len()
                            );
                        }
                    }
                    if is_snapshot {
                        // 分片接收期间只累计到副本表，等 SnapshotDone 一次性落盘重算；
                        // 若单测直接注入无 Welcome 的单包快照（!in_snapshot），则立即套用。
                        if !self.doc.collab.in_snapshot {
                            if let Some(peer) = self.doc.collab.peer.as_ref() {
                                peer.apply_all_to_workbook(&mut self.wb);
                            }
                            if self.doc.calc.manual_calc || self.wb.calc_manual {
                                self.set_deps(sheetcore::formula::deps::Deps::build(&self.wb).into());
                            } else {
                                sheetcore::formula::recalc_all(&mut self.wb);
                                self.set_deps(sheetcore::formula::deps::Deps::build_after_recalc(&self.wb).into());
                            }
                            self.doc_gen = self.doc_gen.wrapping_add(1);
                        }
                    } else if !touched.is_empty() {
                        if !applied_ops.is_empty() {
                            self.record_remote_ops(&applied_ops, before_ops);
                        }
                        self.tasks.last_edit = Some(std::time::Instant::now());
                        if let Some((_, deadline)) = budget {
                            self.fast_recalc_cells_with_deadline(&touched, *deadline, false, false);
                        } else {
                            self.fast_recalc_cells(&touched);
                        }
                        self.wb.dirty = true;
                        self.doc_gen = self.doc_gen.wrapping_add(1);
                        if !hosting && shared_cells_only {
                            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                        }
                    }
                }
                net::NetEvent::Cursor(c) => {
                    // One bounded run of consecutive cursors occupies a single
                    // slot. Never look past another event (especially a barrier).
                    let me = self.doc.collab.peer.as_ref().map(|p| p.site).unwrap_or(0);
                    let tracing = std::env::var_os("SC_C2").is_some();
                    let mut c = c;
                    loop {
                        if tracing {
                            eprintln!("[C2] 收到光标 site={} sheet={} ({},{}) 我={} 当前表={}", c.site, c.sheet, c.row, c.col, me, self.sheet_idx);
                        }
                        if c.site != me {
                            let er = c.end_row.unwrap_or(c.row);
                            let ec = c.end_col.unwrap_or(c.col);
                            self.doc.collab.remote.insert(c.site, (c.sheet, c.name, c.color, c.row, c.col, er, ec));
                        }
                        if budget.is_none() { break; }
                        match events_iter.next_if(|e| matches!(e, net::NetEvent::Cursor(_))) {
                            Some(net::NetEvent::Cursor(next)) => c = next,
                            _ => break,
                        }
                    }
                }
                net::NetEvent::TableFilterRequest { site, conn, revision, sheet, kind, done } => {
                    self.accept_table_filter_request(site, conn, revision, sheet, kind);
                    let _ = done.send(());
                }
                net::NetEvent::PeerEqMetaRequest { site, conn, revision, sheet, kind, done } => {
                    self.accept_peer_eq_meta_request(site, conn, revision, sheet, kind);
                    let _ = done.send(());
                }
                net::NetEvent::SheetMeta { site, sheet, kind, snapshot } => {
                    if site == 0 && !snapshot && kind.is_host_arbitrated_filter() {
                        self.status = match &kind {
                            sheetcore::sync::SheetMetaKind::TableFilter { .. } => {
                                "该表格的筛选已变化，已恢复主持人的筛选条件".into()
                            }
                            _ => "工作表筛选已变化或受限，已恢复主持人的筛选状态".into(),
                        };
                    } else if site == 0 && !snapshot && kind.is_host_arbitrated_meta() {
                        self.set_status_warn("该工作表或工作簿设置已变化或受限，已恢复主持人最新状态");
                    }
                    let hosting = self.net.as_ref().is_some_and(|n| n.hosting);
                    let shared_cells_only =
                        self.tasks.saving.is_none() && self.only_shared_cell_edits();
                    self.handle_remote_sheet_meta(site, sheet, kind, snapshot, hosting, shared_cells_only);
                }
                ev @ (net::NetEvent::HostClosing { .. } | net::NetEvent::Disconnected(_)) => {
                    let (host_closed_gracefully, closing_site, closing_session, msg) = match ev {
                        net::NetEvent::HostClosing { site, session } => (
                            true,
                            Some(site),
                            (!session.is_empty()).then_some(session),
                            "主持人已关闭共享".to_string(),
                        ),
                        net::NetEvent::Disconnected(m) => (false, None, None, m),
                        _ => unreachable!(),
                    };
                    if let Some(net) = &self.net { net.finish_unconfirmed_axis_structure(); }
                    self.doc.collab.media.on_disconnected();
                    if host_closed_gracefully
                        && self.doc.collab.media.has_pending()
                        && self.doc.collab.media.take_deferred_save().is_some()
                    {
                        self.status = "主持人已关闭共享，仍有图片未同步完成，已取消自动另存".into();
                    }
                    if let Some(pending) = self.doc.collab.pending_transfer_move.take() {
                        let verb = if pending.copy { "复制" } else { "移动" };
                        self.doc.collab.transfer_move_rejected = Some((
                            format!(
                                "{verb}工作表「{}」到「{}」",
                                pending.placed_name, pending.dst_title
                            ),
                            msg.clone(),
                        ));
                    }
                    if let Some(site) = closing_site {
                        eprintln!("[net] host #{site} closing: {msg}");
                    } else {
                        eprintln!("[net] disconnected: {msg}");
                    }
                    self.interrupt_delegated_save();
                    if !self.doc.collab.joined_doc {
                        // 首次握手即未连通（例如对端防火墙尚未放行）：立即恢复单机无感可编辑态；
                        // 若明确是端口拒绝或主持人已优雅关闭，不误写防火墙受阻提示。
                        let retrying = self.keep_guest_rejoin();
                        let is_refused = host_closed_gracefully
                            || msg.contains("10061")
                            || msg.to_ascii_lowercase().contains("refused")
                            || msg.contains("积极拒绝")
                            || msg.contains("拒绝连接");
                        if !is_refused && !retrying {
                            if let Some(p) = self.wb.path.clone() {
                                let me_hint = self.app.my_name.clone();
                                crate::bg_gate::spawn_named("cellan-collaboration-events", move || {
                                    session_lock::write_join_blocked_hint(&p, &me_hint);
                                });
                            }
                        }
                        self.net = None;
                        self.doc.collab.outbox.clear();
                        self.discard_room_peer();
                        self.doc.collab.peers_list.clear();
                        self.doc.collab.pending_edit = None;
                        self.doc.collab.requested_lock = None;
                        self.doc.collab.in_snapshot = false;
                        self.doc.collab.snapshot_is_delta = false;
                        self.doc.collab.room_lost = false;
                        self.doc.collab.host_closed_gracefully = false;
                        self.doc.collab.closed_host_session = None;
                        self.doc.collab.urgent_failover = false;
                        self.doc.collab.failover_retry_at = None;
                        self.doc.collab.rejoin_style_baseline = None;
                        self.reset_struct_history();
                        self.doc.collab.shift_intro.baseline_struct_rev = 0;
                        self.doc.collab.shift_intro.overlay = None;
                        self.doc.collab.media.clear_keeping_unhydrated_remote_dispimg();
                        if self
                            .workspace.pending_home_join_doc
                            .is_some_and(|(uid, _, _)| uid == self.doc_uid)
                        {
                            let err_msg = format!("连接失败：{msg}");
                            self.status = err_msg.clone();
                            self.revert_pending_home_join(Some(err_msg));
                        } else if retrying {
                            self.status = format!("{msg}，当前改动已保留在本地，正在自动重新加入");
                        } else if is_refused {
                            self.status = format!("{msg}（原主持人可能已退出，正在重新发现会话）");
                            if self.dialogs.collab_chart_app.members_open {
                                self.dialogs.collab_chart_app.members_join_error = Some(format!("连接失败：{msg}"));
                            }
                        } else {
                            self.status = format!(
                                "{msg}（对端防火墙可能拦截了连接；已通知对方一键放行，后台将自动重连）"
                            );
                            if self.wb.path.is_some() {
                                let disp = self.dialogs.collab_chart_app.join_addr.clone();
                                self.set_notice(NoticeBanner {
                                    level: NoticeLevel::Warn,
                                    title: "无法连接共享主持人，当前处于离线单机状态".into(),
                                    detail: format!(
                                        "{msg}（目标：{disp}，对端防火墙可能拦截了协作端口，已通知对方一键放行）。在此期间的本地编辑无法直接覆盖原文件，请等待重连或「另存为」保留副本。"
                                    ),
                                    actions: vec![
                                        ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                                        ("另存为".into(), NoticeAction::SaveAs),
                                    ],
                                    tag: Some("collab_fw_blocked"),
                                    target_doc_uid: Some(self.doc_uid),
                                });
                            }
                            if self.dialogs.collab_chart_app.members_open {
                                self.dialogs.collab_chart_app.members_join_error = Some(format!("连接失败：{msg}"));
                            }
                        }
                    } else {
                        if !self.doc.collab.room_lost && self.doc.collab.rejoin_style_baseline.is_none() {
                            self.doc.collab.rejoin_style_baseline = Some(Box::new(self.wb.clone()));
                        }
                        let recorded_session = closing_session.or_else(|| {
                            self.net
                                .as_ref()
                                .map(|n| n.connected_room_id())
                                .filter(|s| !s.is_empty())
                        });
                        let can_auto = self
                            .wb
                            .path
                            .as_deref()
                            .is_some_and(|p| self.can_auto_share(p));
                        self.doc.collab.room_lost = true;
                        self.doc.collab.host_closed_gracefully = host_closed_gracefully;
                        self.doc.collab.closed_host_session = recorded_session;
                        self.doc.collab.urgent_failover = can_auto;
                        self.doc.collab.failover_retry_at = None;
                        self.rescue_pending_pivot_sync_on_disconnect();
                        let notice = if host_closed_gracefully && can_auto {
                            NoticeBanner {
                                level: NoticeLevel::Info,
                                title: "原主持人已关闭，正在自动顺延接管".into(),
                                detail: "正在无缝切换至新的在线主持人，当前改动已保留在本地。".into(),
                                actions: vec![("打开协作面板".into(), NoticeAction::ReconnectCollab)],
                                tag: Some("collab_lost"),
                                target_doc_uid: Some(self.doc_uid),
                            }
                        } else if host_closed_gracefully {
                            NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: "主持人已关闭共享".into(),
                                detail: "原主持人已关闭此本机共享会话，当前改动仅保留在本地，可另存为副本或手动开启共享。".into(),
                                actions: vec![("打开协作面板".into(), NoticeAction::ReconnectCollab)],
                                tag: Some("collab_lost"),
                                target_doc_uid: Some(self.doc_uid),
                            }
                        } else {
                            NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: "协作连接已断开".into(),
                                detail: format!("{msg}，当前改动仅保留在本地，正在后台重连或可手动接任主持人。"),
                                actions: vec![("打开协作面板".into(), NoticeAction::ReconnectCollab)],
                                tag: Some("collab_lost"),
                                target_doc_uid: Some(self.doc_uid),
                            }
                        };
                        self.set_notice(notice);
                        if std::env::var("SC_PROMOTE").is_ok() {
                            self.promote_to_host();
                        }
                    }
                    self.on_collab_session_boundary_changed("协作连接已断开，当前 AI 会话已重置。");
                }
                net::NetEvent::ProtocolUpgradeNotice { negotiation, message } => {
                    let peer_gen = negotiation.peer_gen();
                    eprintln!("[net] protocol upgrade notice (peer_gen={peer_gen}): {message}");
                    self.status = message.clone();
                    let title = if peer_gen < sheetcore::sync::PROTOCOL_GEN_CURRENT {
                        format!("检测到第 {peer_gen} 代过渡协作协议，建议升级")
                    } else {
                        format!("检测到第 {peer_gen} 代新版协作协议，建议升级本机")
                    };
                    self.set_notice(NoticeBanner {
                        level: NoticeLevel::Info,
                        title,
                        detail: message,
                        actions: vec![
                            ("检查更新".into(), NoticeAction::CheckUpdate),
                            ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                        ],
                        tag: Some("collab_protocol_upgrade"),
                        target_doc_uid: Some(self.doc_uid),
                    });
                }
                net::NetEvent::Denied(reason) => {
                    eprintln!("[net] denied: {reason}");
                    self.interrupt_delegated_save();
                    let source_unconfirmed = matches!(
                        reason.as_str(),
                        net::UNCONFIRMED_TAKEOVER | net::UNCONFIRMED_NATIVE_SOURCE
                            | net::UNCONFIRMED_EXTENDED_LAYOUT | net::UNCONFIRMED_FILTER_TIME
                            | net::UNCONFIRMED_PIVOT_ORDER | net::UNCONFIRMED_EXTERNAL_PIVOT
                    );
                    let is_protocol_rejection = self
                        .net
                        .as_ref()
                        .and_then(|n| n.protocol_negotiation())
                        .is_some_and(|n| n.is_rejected())
                        || (!source_unconfirmed && sheetcore::sync::is_protocol_upgrade_message(&reason));
                    if is_protocol_rejection {
                        self.handle_protocol_mismatch_rejection(reason);
                    } else {
                        // 核对不通过说明接任者缺少本机修改，重试没有意义。其余原因可能只是连到了旧地址。
                        let retrying = if source_unconfirmed {
                            self.doc.collab.guest_rejoin = None;
                            false
                        } else {
                            self.keep_guest_rejoin()
                        };
                        // 占用卡指向旧会话之类的拒绝会自行消除，保留自动加入并按退避重试。
                        // 占用卡里的随机密钥被拒，通常是主持人刚重启而新卡尚未写好，同样会自行消除。
                        let stale_secret = net::join_denied_by_password(&reason)
                            && self.doc.collab.join_backoff.as_ref().is_some_and(|b| b.card_secret);
                        let may_clear = self.wb.path.is_some()
                            && (stale_secret || net::join_denial_may_clear(&reason));
                        let will_rejoin =
                            !retrying && may_clear && self.doc.collab.auto_share && !self.wb.dirty;
                        if may_clear {
                            self.defer_auto_join_after_denial();
                        } else {
                            // 只对这张占用卡停止自动加入，不改用户的自动协作开关：主持人离开后
                            // 仍要能自动开房，手动加入后也仍要能顺延接任。
                            if let Some(b) = self.doc.collab.join_backoff.as_mut() {
                                b.blocked = true;
                            }
                            self.doc.collab.host_resume =
                                self.wb.path.clone().map(crate::doc_session::HostResume::new);
                        }
                        // 重连被拒（例如宿主还挂着旧连接的同一站点号）后，自动发现会换新站点重新加入；
                        // 丢掉副本前先把自己的编辑暂存，新会话快照落定后补发
                        if self.doc.collab.joined_doc || self.doc.collab.room_lost
                            || (matches!(reason.as_str(),
                                net::UNCONFIRMED_NATIVE_SOURCE | net::UNCONFIRMED_EXTENDED_LAYOUT
                                    | net::UNCONFIRMED_FILTER_TIME)
                                && !self.doc.collab.shift_intro.room_id.is_empty())
                        {
                            self.stash_own_ops_for_rejoin();
                        }
                        if let Some(n) = self.net.take() {
                            n.shutdown();
                        }
                        self.doc.collab.outbox.clear();
                        self.discard_room_peer();
                        self.doc.collab.remote.clear();
                        self.doc.collab.peers_list.clear();
                        self.doc.collab.locks = sheetcore::sync::LockTable::default();
                        self.doc.collab.pending_edit = None;
                        self.doc.collab.my_lock = None;
                        self.doc.collab.requested_lock = None;
                        self.doc.collab.last_cursor = None;
                        self.doc.collab.room_lost = false;
                        self.doc.collab.rejoin_style_baseline = None;
                        self.doc.collab.joined_doc = false;
                        self.doc.collab.in_snapshot = false;
                        self.doc.collab.snapshot_is_delta = false;
                        self.reset_struct_history();
                        self.doc.collab.shift_intro.baseline_struct_rev = 0;
                        self.doc.collab.shift_intro.overlay = None;
                        self.doc.collab.media.clear_keeping_unhydrated_remote_dispimg();
                        let err_msg = if retrying {
                            format!("加入失败：{reason}。当前改动已保留在本地，正在自动重新加入")
                        } else if will_rejoin {
                            "协作会话已变更，正在自动重新加入当前主持人".to_string()
                        } else {
                            format!("加入失败：{reason}")
                        };
                        // 反复被拒说明并非刚重启，须让用户知道自己仍处于离线状态。
                        let keeps_failing =
                            self.doc.collab.join_backoff.as_ref().is_some_and(|b| b.failures >= 3);
                        if !retrying && (!will_rejoin || keeps_failing) {
                            if self.wb.path.is_some() {
                                self.set_collab_join_denied_notice(&reason);
                            }
                        }
                        self.status = err_msg.clone();
                        self.revert_pending_home_join(Some(err_msg));
                    }
                    self.on_collab_session_boundary_changed("协作加入被拒绝，当前 AI 会话已重置。");
                }
                net::NetEvent::SaveRequested { site, name } => {
                    // A second Ctrl+S while waiting must not extend the original deadline.
                    if let Some(net) = self.net.as_ref().filter(|n| n.hosting) {
                        let id = net.handle_id();
                        let waiting = &mut self.tasks.deferred_save_requests;
                        if !waiting.iter().any(|&(handle, guest, ..)| (handle, guest) == (id, site)) {
                            waiting.push((id, site, name, std::time::Instant::now()));
                        }
                    }
                }
                net::NetEvent::SaveRejected { reason } => {
                    if self.wb.path.is_some() && !self.is_shared_client_source()
                        && self.doc.collab.delegated_save_pending.is_some_and(|(id, _)| id == self.doc_uid)
                    {
                        self.doc.load.push_notice(doc_io::save::unconfirmed_original_notice(
                            self.doc_uid, reason.clone(),
                        ));
                    }
                    let pending_uid = self
                        .doc
                        .collab
                        .delegated_save_pending
                        .take()
                        .map(|(u, _)| u)
                        .unwrap_or(self.doc_uid);
                    if self.closing_document(pending_uid) {
                        self.pause_close(pending_uid, Some(reason.clone()));
                    }
                    self.set_status_warn(reason);
                }
                net::NetEvent::RoomAutosave(enabled) => {
                    if let Some(net) = self.net.as_ref() {
                        // A newer click may already have crossed this queued event.
                        let current = net.room_autosave().unwrap_or(enabled);
                        self.tasks.shared_autosave = Some(current);
                    }
                }
                net::NetEvent::AuditModeRequested { site, name, strict } => {
                    if self.net.as_ref().is_some_and(|n| n.hosting) {
                        match self.handle_guest_audit_mode_request(&name, strict) {
                            Ok(log) => {
                                if let Some(net) = self.net.as_ref() {
                                    net.publish_audit_sync_arc(log);
                                }
                            }
                            Err(reason) => {
                                if let Some(net) = self.net.as_ref() {
                                    net.reject_audit_mode_request(site, reason);
                                }
                            }
                        }
                    }
                }
                net::NetEvent::AuditModeRejected { reason } => {
                    self.set_status_warn(reason);
                }
                net::NetEvent::RangeUnlockRequested {
                    site,
                    sheet,
                    title,
                    password,
                } => {
                    if self.net.as_ref().is_some_and(|n| n.hosting) {
                        let res = self.wb.verify_protected_range_unlock(sheet, &title, &password);
                        match res {
                            Ok(pr) => {
                                if let Some(identity) =
                                    self.wb.sheets.get(sheet).map(|sh| sh.identity)
                                {
                                    let entry = self
                                        .doc
                                        .collab
                                        .peer_range_grants
                                        .entry((site, identity))
                                        .or_default();
                                    if !entry.iter().any(|g| g == &pr) {
                                        entry.push(pr);
                                    }
                                }
                                if let Some(net) = self.net.as_ref() {
                                    net.reply_range_unlock(
                                        site,
                                        sheet,
                                        title,
                                        true,
                                        String::new(),
                                    );
                                }
                            }
                            Err(reason) => {
                                if let Some(net) = self.net.as_ref() {
                                    net.reply_range_unlock(
                                        site,
                                        sheet,
                                        title,
                                        false,
                                        reason.into(),
                                    );
                                }
                            }
                        }
                    }
                }
                net::NetEvent::RangeUnlockResult {
                    sheet,
                    title,
                    granted,
                    reason,
                } => {
                    if granted {
                        if let Ok(pr) = self.wb.protected_range_for_unlock(sheet, &title).cloned() {
                            let identity = self.wb.sheet(sheet).identity;
                            self.status = format!("已允许编辑区域「{}」", pr.title);
                            let exists = self.doc.analysis.range_grants.iter().any(|(d, sid, g)| {
                                *d == self.doc_uid && *sid == identity && g == &pr
                            });
                            if !exists {
                                self.doc
                                    .analysis
                                    .range_grants
                                    .push((self.doc_uid, identity, pr));
                            }
                        } else {
                            self.set_status_warn("可编辑区域已变更，请重新申请解锁".to_string());
                        }
                    } else {
                        let msg = if reason.is_empty() {
                            "解锁受保护区域未获主持人通过".to_owned()
                        } else {
                            reason
                        };
                        self.set_status_warn(msg);
                    }
                }
                net::NetEvent::Saved {
                    room_id, acked_op_ts, clock, watermark_seq, biff8, ooxml_charts, ooxml_revision,
                } => {
                    // 后台标签可能尚在处理旧批次，而读取线程已切换到新房间的水位。
                    let Some(room) = self.net.as_ref().map(|n| n.save_receipt_room()) else { continue };
                    let current = room.lock().unwrap_or_else(|e| e.into_inner());
                    if self.doc.collab.shift_intro.room_id != room_id || *current != room_id {
                        continue;
                    }
                    let dirty = self.wb.dirty;
                    doc_io::save::receive_host_save_with_receipts(
                        self,
                        acked_op_ts,
                        clock,
                        watermark_seq,
                        biff8,
                        ooxml_charts,
                    );
                    if self.is_shared_client_source() {
                        // A save can finish while the guest has newer edits. Keep
                        // its link, but authorize no write until a later receipt
                        // actually covers the document (or this guest promotes).
                        if let Some(mut revision) = ooxml_revision {
                            if let Some((room, pending)) = &self.doc.collab.pending_ooxml
                                && (*room == room_id
                                    || self.wb.shared_disk_digest_for_current_path()
                                        == Some(pending.previous))
                                && pending.saved == revision.previous
                            {
                                revision.previous = pending.previous;
                            }
                            let clean_receipt_covers = !dirty
                                && !self.wb.dirty
                                && !self.tasks.adopting_save_in_flight()
                                && self.doc.collab.outbox.batch_ack_satisfied(acked_op_ts)
                                && self
                                    .net
                                    .as_ref()
                                    .is_none_or(|n| n.save_watermark_satisfied(watermark_seq))
                                && self
                                    .doc
                                    .collab
                                    .required_save_clock()
                                    .is_some_and(|required| required <= clock);
                            if (dirty && !self.wb.dirty) || clean_receipt_covers {
                                if clean_receipt_covers
                                    && let Some(net) = self.net.as_ref()
                                {
                                    net.clear_saved_watermark(watermark_seq);
                                }
                                if self.wb.accept_shared_ooxml_revision(revision) {
                                    self.doc.collab.pending_ooxml = None;
                                    self.doc.collab.wb_base_hash = hex::encode(revision.saved);
                                    self.tasks.base_hash_rx = None;
                                }
                            } else if self.wb.shared_disk_digest_for_current_path()
                                == Some(revision.previous)
                            {
                                self.doc.collab.pending_ooxml = Some((room_id, revision));
                            }
                        }
                        if dirty && !self.wb.dirty && let Some(n) = self.net.as_mut() {
                            n.remember_saved_inputs(&self.wb);
                        }
                    }
                    // M9 / H12: Rebase/compact guest `Peer::cells` overlay into an immutable
                    // compacted `BaselineBook` once the workbook is clean, outbox is drained,
                    // and the save watermark is satisfied so delayed ops (`ts <= cutoff`)
                    // never resurrect deleted cells or invert equal-timestamp LWW tiebreaks.
                    const PEER_OVERLAY_COMPACT_THRESHOLD: usize = 16_384;
                    if !self.wb.dirty
                        && self.doc.collab.outbox.is_empty()
                        && self
                            .net
                            .as_ref()
                            .is_none_or(|n| n.save_watermark_satisfied(watermark_seq))
                        && let Some(peer) = self.doc.collab.peer.as_mut()
                        && peer.cells.overlay_len() >= PEER_OVERLAY_COMPACT_THRESHOLD
                    {
                        let cutoff = clock.max(acked_op_ts).max(1);
                        let base = sheetcore::sync::BaselineBook::compacted_from_workbook(
                            &self.wb,
                            cutoff,
                        );
                        let evicted = peer.cells.compact_guest_overlay(base, cutoff);
                        peer.clock = peer.clock.max(cutoff);
                        if evicted > 0 {
                            crate::recalc_sched::collect_current_thread_heap();
                        }
                    }
                }
                net::NetEvent::PeerAuditIdentity { site, author } => {
                    self.doc.audit.audit_state.peer_identities.insert(site, author);
                }
                net::NetEvent::PeerAuditAttest {
                    site,
                    doc_id,
                    base_seq,
                    changes_digest,
                    pubkey_hex,
                    sig_hex,
                } => {
                    if self
                        .wb
                        .audit
                        .log
                        .as_ref()
                        .is_some_and(|l| l.doc_id == doc_id && l.head_seq() == base_seq)
                    {
                        let author = self
                            .doc.audit.audit_state
                            .peer_identities
                            .get(&site)
                            .cloned()
                            .unwrap_or_else(|| sheetcore::audit::AuditAuthor {
                                display_name: self.peer_display_name(site),
                                os_user: String::new(),
                                machine: String::new(),
                                pubkey_hex: pubkey_hex.clone(),
                            });
                        self.doc.audit.audit_state.record_peer_attestation(
                            site,
                            sheetcore::audit::PeerAttestationInput {
                                author,
                                changes_digest,
                                sig_hex,
                                attested_by_peer: true,
                            },
                        );
                    }
                }
                net::NetEvent::AuditSync {
                    doc_id,
                    head_seq,
                    payload_b64,
                } => {
                    if !doc_id.is_empty() && head_seq > 0 {
                        self.on_receive_audit_sync(crate::audit_ui::AuditPayload::from_room(
                            doc_id, head_seq, payload_b64,
                        ));
                    }
                }
                net::NetEvent::PeerUpdateOffer {
                    peer_site,
                    peer_name,
                    manifest,
                } => {
                    let peer_name = if peer_name.is_empty() {
                        self.doc.collab.peers_list.iter()
                            .find(|(s, _, _)| *s == peer_site)
                            .map(|(_, n, _)| n.clone())
                            .unwrap_or_else(|| format!("成员#{peer_site}"))
                    } else {
                        peer_name
                    };
                    let offer = update::AvailableUpdate {
                        manifest,
                        source: update::UpdateSource::CollabPeer { peer_site, peer_name },
                    };
                    if self.app.update_ui.offer(offer, Some(self.doc_uid)) {
                        self.status = "协作成员提供了新版，请更新后再继续使用。".into();
                    }
                }
                net::NetEvent::PeerUpdateProgress { attempt, received, total } => {
                    self.app.update_ui.note_peer_progress(
                        self.doc_uid,
                        attempt,
                        received,
                        total,
                        std::time::Instant::now(),
                    );
                }
                net::NetEvent::PeerUpdateReady { attempt, version, verified_exe } => {
                    if !self.app.update_ui.begin_peer_install(self.doc_uid, attempt, &version) {
                        let _ = std::fs::remove_file(verified_exe);
                        continue;
                    }
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.app.update_ui.rx = Some(rx);
                    crate::bg_gate::spawn_named("cellan-collaboration-events", move || {
                        let result = match update::install_in_place(&verified_exe) {
                            Ok(_) => UpdateWorkerMsg::InstalledInPlace { version },
                            Err(e) => UpdateWorkerMsg::Failed(e),
                        };
                        let _ = tx.send(result);
                    });
                }
                net::NetEvent::PeerUpdateFailed(attempt, err) => {
                    if self.app.update_ui.receiving_from(self.doc_uid, attempt) {
                        self.status = format!("协作同步更新失败：{err}");
                        self.app.update_ui.fail_download(err);
                    }
                }
                net::NetEvent::Error(msg) => self.status = msg,
            }
        }
        if merged_result_changed {
            crate::recalc_sched::queue_merge_refresh(self);
        }
        self.keep_queued_coverage(&mut seen_gen);
        self.answer_deferred_save_requests(budget.map(|(ctx, _)| ctx));
        self.poll_guest_media(budget.map(|(ctx, _)| ctx));
        if !self.workspace.polling_parked_collab {
            self.drain_completed_transfer_moves();
        }
        if !prefetched && !self.workspace.polling_parked_collab {
            self.poll_parked_collab_tabs(None);
        }
    }

    /// A change from the room raised the document generation while edits of this member still
    /// wait in the queue. Nothing local was added, so sending the queue still shares everything.
    pub(crate) fn keep_queued_coverage(&mut self, seen_gen: &mut u64) {
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            self.doc.collab.outbox.clear_pending_delegated_coverage();
        }
        if *seen_gen != self.doc_gen {
            self.doc.collab.outbox.advance_pending_delegated_coverage_gen(
                self.doc_uid,
                *seen_gen,
                self.doc_gen,
            );
            *seen_gen = self.doc_gen;
        }
    }

    /// Try after applying the batch so a request can include edits that arrived beside it.
    /// Keep the original connection and deadline while the host is temporarily busy.
    fn answer_deferred_save_requests(&mut self, ctx: Option<&egui::Context>) {
        if self.tasks.deferred_save_requests.is_empty() {
            return;
        }
        let mut waiting = std::mem::take(&mut self.tasks.deferred_save_requests);
        waiting.retain(|(connection, site, name, since)| {
            let Some(net) = self.net.as_ref().filter(|n| {
                n.hosting && n.is_live() && n.handle_id() == *connection
            }) else { return false };
            if since.elapsed() >= std::time::Duration::from_secs(5) {
                net.reject_save_request(*site, "共享工作簿仍在同步编辑或刷新透视表，请稍后再保存。".into());
                return false;
            }
            !self.try_answer_save_request(*site, name)
        });
        if !waiting.is_empty() && let Some(ctx) = ctx {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        self.tasks.deferred_save_requests = waiting;
    }

    /// False means the same host can retry after applying outstanding writes or a refresh.
    fn try_answer_save_request(&mut self, site: u32, name: &str) -> bool {
        let Some(net) = self.net.as_ref().filter(|n| n.hosting) else { return true };
        let refreshing = if self.workspace.polling_parked_collab {
            self.doc.calc.parked_pivot.is_some()
        } else {
            self.pivot_ui.bg_rx.is_some()
        };
        let signed = self.wb.document_signature_source.is_some();
        if refreshing && signed {
            net.reject_save_request(site, "主持人正在刷新透视表，请刷新完成后再保存。".into());
            return true;
        }
        if self.wb.path.is_none() {
            net.reject_save_request(
                site,
                "共享工作簿尚未保存过。请先在发起共享的电脑上选择保存位置，或按 Ctrl+Shift+S 另存本地副本。".into(),
            );
            self.set_status_warn(format!(
                "{name} 保存时未找到共享原件的位置。请按 Ctrl+S 选择保存位置。"
            ));
            return true;
        }
        if self.tasks.open_rx.is_some() || self.tasks.busy {
            net.reject_save_request(site, "主持人正在加载工作簿，请稍后再保存。".into());
            return true;
        }
        if self.tasks.exporting_copy {
            // A copy does not replace the original or its session. Retry the
            // shared save once the snapshot writer releases the slot.
            return false;
        }
        if let Some(pending) = &self.tasks.saving {
            if signed {
                net.reject_save_request(
                    site,
                    "主持人正在保存已签名工作簿，新改动需在保存完成后由主持人选择证书再次签署。".into(),
                );
            } else if pending.changes_path(self.wb.path.as_deref())
                || pending.host.as_ref().is_some_and(|(id, ..)| *id != net.session_id)
            {
                net.reject_save_request(site, "主持人正在另存副本或已切换协作会话，请稍后再保存。".into());
            } else if refreshing || net.has_pending_host_writes() {
                return false;
            } else if self.wb.dirty {
                self.tasks.manual_save_queued = true;
                if !self.tasks.queued_save_requesters.contains(&site) {
                    self.tasks.queued_save_requesters.push(site);
                }
            } else if let Some((_, clock, Some(cursor))) = &pending.host {
                // Even a no-op can advance the room clock. Wait for a fresh receipt in that case.
                if net.current_watermark_cursor() != Some(*cursor)
                    || self.doc.collab.peer.as_ref().is_some_and(|p| p.clock > *clock)
                {
                    return false;
                }
                if !self.tasks.pending_save_requesters.contains(&site) {
                    self.tasks.pending_save_requesters.push(site);
                }
            } else {
                net.reject_save_request(site, "当前保存无法确认共享原件，请稍后再保存。".into());
            }
            return true;
        }
        if refreshing || (!signed && net.has_pending_host_writes()) {
            return false;
        }
        if !self.wb.dirty {
            let Some(cursor) = net.current_watermark_cursor() else { return false };
            let clock = self.doc.collab.peer.as_ref().map_or(0, |p| p.clock);
            let biff8 = self.wb.biff8_source.map(|source| {
                sheetcore::sync::Biff8SaveReceipt::new(Some(source), source, &[])
            });
            net.notify_saved_receipt_with_biff8(clock, Some(cursor), biff8);
            return true;
        }
        if signed {
            if self.workspace.polling_parked_collab {
                net.reject_save_request(
                    site,
                    "该已签名工作簿位于主持人的后台标签页，已提醒主持人切换标签页并选择证书签署保存。".into(),
                );
                self.set_notice(NoticeBanner {
                    level: NoticeLevel::Warn,
                    title: "协作成员请求保存已签名工作簿".into(),
                    detail: "该后台工作簿包含数字签名，请切换至此标签页并选择证书完成保存。".into(),
                    actions: Vec::new(),
                    tag: Some("collab_save_resign"),
                    target_doc_uid: Some(self.doc_uid),
                });
            } else {
                self.status = "协作成员请求保存，请选择签署此工作簿的证书".into();
                self.open_resign_dialog_for_guest(site);
            }
            return true;
        }
        // A write can arrive between the cheap queue check and snapshot capture.
        let host = self.save_host();
        if host.as_ref().is_none_or(|(_, _, cursor)| cursor.is_none()) {
            return false;
        }
        let other_paths = self.other_document_paths(self.workspace.active_tab);
        match doc_io::save::start_committed_save(self, false, &other_paths, host, None, None) {
            Ok(_) => {
                if let Some(pending) = &mut self.tasks.saving {
                    pending.quiet = true;
                }
                if !self.tasks.pending_save_requesters.contains(&site) {
                    self.tasks.pending_save_requesters.push(site);
                }
            }
            Err(msg) => {
                let mut rejected = vec![site];
                for queued in std::mem::take(&mut self.tasks.queued_save_requesters) {
                    if !rejected.contains(&queued) {
                        rejected.push(queued);
                    }
                }
                if let Some(net) = self.net.as_ref() {
                    for req_site in rejected {
                        net.reject_save_request(
                            req_site,
                            format!("主持人保存失败：{msg}"),
                        );
                    }
                }
                self.status = msg;
            }
        }
        true
    }

    fn reconcile_guest_media_manifest(
        &mut self,
        overlay: &sheetcore::cell_shift_patch::CellShiftOverlay,
        adopt_host_sheets: bool,
        pre_overlay_disk_parts: &std::collections::HashSet<String>,
        ctx: Option<&egui::Context>,
    ) {
        let Some((conn_gen, media_supported, guest_cache)) = self.net.as_ref().and_then(|n| {
            (!n.hosting).then(|| {
                (
                    n.connection_generation(),
                    n.supports_media_channel(),
                    n.guest_media_cache(),
                )
            })
        }) else {
            return;
        };

        let is_disk_backed = !adopt_host_sheets && self.wb.path.is_some();
        let mut hydrated_pic_digests: std::collections::HashMap<String, sheetcore::pic::MediaDigest> =
            std::collections::HashMap::new();
        for sh in &self.wb.sheets {
            for pic in &sh.pictures {
                if let Some(data) = &pic.data
                    && !hydrated_pic_digests.contains_key(&pic.part)
                {
                    hydrated_pic_digests
                        .insert(pic.part.clone(), sheetcore::pic::MediaDigest::of_arc(data));
                }
            }
        }

        let mut pic_refs = Vec::new();
        let mut local_parts_to_verify = Vec::new();
        if let Some(manifest) = overlay.picture_media_manifest() {
            for entry in manifest {
                let already_hydrated = hydrated_pic_digests
                    .get(&entry.part)
                    .is_some_and(|d| d.sha256 == entry.sha256 && d.byte_len == entry.byte_len);
                let disk_fast_path = is_disk_backed
                    && self.doc.collab.snapshot_is_delta
                    && !entry.in_memory
                    && pre_overlay_disk_parts.contains(&entry.part);
                let needs_fetch = !already_hydrated && !disk_fast_path;
                if needs_fetch && is_disk_backed {
                    local_parts_to_verify.push((entry.part.clone(), entry.sha256, entry.byte_len));
                }
                pic_refs.push(crate::collab_media::ManifestPictureRef {
                    part: entry.part.clone(),
                    sha256: entry.sha256,
                    byte_len: entry.byte_len,
                    needs_fetch,
                });
            }
        }

        let mut ci_refs = Vec::new();
        if let Some(metas) = overlay.cell_image_metas() {
            for meta in metas {
                let already_present = self.wb.cell_images.get(&meta.id).is_some_and(|img| {
                    let d = img.media_digest();
                    d.sha256 == meta.sha256 && d.byte_len == meta.byte_len
                });
                ci_refs.push(crate::collab_media::PendingCellImageMeta {
                    id: meta.id.clone(),
                    ext: meta.ext.clone(),
                    alt: meta.alt.clone(),
                    width: meta.width,
                    height: meta.height,
                    sha256: meta.sha256,
                    byte_len: meta.byte_len,
                    needs_fetch: !already_present,
                });
            }
        }

        let any_fetch = pic_refs.iter().any(|p| p.needs_fetch) || ci_refs.iter().any(|c| c.needs_fetch);
        self.clear_notice_tag("collab_media_failed");
        self.doc.collab.media.reset_from_manifest(
            conn_gen,
            media_supported,
            pic_refs,
            ci_refs,
            any_fetch,
        );
        if any_fetch {
            let pending_digests = self.doc.collab.media.pending_digests_snapshot();
            let local_pkg = is_disk_backed
                .then(|| self.wb.media_package_source())
                .flatten();
            let (rx, cancel) = spawn_guest_media_cache_probe(
                conn_gen,
                guest_cache,
                pending_digests,
                local_pkg,
                local_parts_to_verify,
                ctx.cloned(),
            );
            self.doc.collab.media.install_cache_probe(rx, cancel);
            if adopt_host_sheets {
                let n = self.doc.collab.media.pending_count();
                self.status = format!("已加入协作，正在后台同步 {n} 项图片资源…");
            }
        }
    }

    pub(crate) fn poll_guest_media(&mut self, ctx: Option<&egui::Context>) {
        if let Some(hydrated_batch) = self.doc.collab.media.poll_cache_probe() {
            for (targets, bytes) in hydrated_batch {
                self.hydrate_media_targets(targets, bytes, ctx);
            }
        }
        self.pump_guest_media_scheduler(ctx);
        self.maybe_resume_deferred_media_save();
    }

    pub(crate) fn pump_guest_media_scheduler(&mut self, ctx: Option<&egui::Context>) {
        let can_pull = self.net.as_ref().is_some_and(|n| {
            !n.hosting && n.is_live() && n.supports_media_channel()
        }) && !self.doc.collab.room_lost;
        if !can_pull || !self.doc.collab.media.has_pending() {
            return;
        }
        let now = std::time::Instant::now();
        let (expired_req_ids, any_perm_fail) =
            self.doc.collab.media.expire_stalled_in_flight(now);
        if let Some(net) = self.net.as_ref() {
            for req_id in expired_req_ids {
                net.cancel_media(req_id);
            }
        }
        if any_perm_fail {
            let failed_n = self.doc.collab.media.failed_count().max(1);
            self.set_notice(NoticeBanner {
                level: NoticeLevel::Warn,
                title: "部分远端图片未能同步".into(),
                detail: format!(
                    "有 {failed_n} 项媒体资源拉取超时；重新连接或刷新后可重试。"
                ),
                actions: Vec::new(),
                tag: Some("collab_media_failed"),
                target_doc_uid: Some(self.doc_uid),
            });
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
            self.maybe_resume_deferred_media_save();
        }
        let reqs = self.doc.collab.media.next_requests_to_dispatch(
            now,
            crate::collab_media::GUEST_MAX_IN_FLIGHT_DIGESTS,
        );
        if let Some(net) = self.net.as_ref() {
            for req in reqs {
                net.request_media(req.req_id, req.sha256, req.priority);
            }
        }
        if let (Some(wake_at), Some(ctx)) = (self.doc.collab.media.next_wakeup_at(), ctx) {
            ctx.request_repaint_after(wake_at.saturating_duration_since(now));
        }
    }

    fn apply_guest_media_asset(
        &mut self,
        conn_gen: u64,
        sha256: [u8; 32],
        bytes: Arc<Vec<u8>>,
        ctx: Option<&egui::Context>,
    ) {
        let Some(targets) = self.doc.collab.media.on_asset_ready(conn_gen, sha256) else {
            return;
        };
        self.hydrate_media_targets(targets, bytes, ctx);
        self.pump_guest_media_scheduler(ctx);
        self.maybe_resume_deferred_media_save();
    }

    fn hydrate_media_targets(
        &mut self,
        targets: crate::collab_media::HydrationTargets,
        bytes: Arc<Vec<u8>>,
        ctx: Option<&egui::Context>,
    ) {
        let mut any_hydrated = false;
        self.doc.collab.fill_synced_pictures(self.doc_uid, &targets.parts, &bytes);
        if !targets.parts.is_empty()
            && self.wb.hydrate_picture_parts(&targets.parts, Arc::clone(&bytes)) > 0
        {
            any_hydrated = true;
        }
        let mut any_cell_image_hydrated = false;
        for ci in targets.cell_images {
            let img = sheetcore::cell_images::CellImage {
                data: Arc::clone(&bytes),
                ext: ci.ext,
                alt: ci.alt,
                width: ci.width,
                height: ci.height,
            };
            if self.wb.hydrate_cell_image(ci.id, img) {
                any_hydrated = true;
                any_cell_image_hydrated = true;
            }
        }
        if any_cell_image_hydrated {
            self.caches.cf_inputs.grid.viewport.key = None;
        }
        if let Some((done, total)) = self.doc.collab.media.progress_summary() {
            if self.doc.collab.media.has_deferred_save() {
                let rem = total.saturating_sub(done);
                self.status = format!("正在同步剩余 {rem} 项图片（{done}/{total}），完成后将自动继续另存…");
            }
        } else if any_hydrated && self.doc.collab.media.failed_count() == 0 {
            self.clear_notice_tag("collab_media_failed");
        }
        if any_hydrated && let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }

    /// H-17: After undoing a `CanvasObjects` deletion of >8 MiB / batch >24 MiB floating
    /// pictures, restore bytes from Host undo backup (re-authorizing whitelist) or trigger
    /// Gen 9 `collab_media` hydration / cache lookup on Guests.
    pub(crate) fn reconcile_canvas_undo_media(
        &mut self,
        digests: &[(String, [u8; 32], u64)],
        ctx: Option<&egui::Context>,
    ) {
        if digests.is_empty() {
            return;
        }
        let Some(net) = self.net.as_ref() else {
            // Outside a room only the history still has the bytes.
            for (part, sha256, _) in digests {
                if let Some(bytes) = self.undo.deleted_media(sha256) {
                    self.wb.hydrate_picture_parts(std::slice::from_ref(part), bytes);
                }
            }
            return;
        };
        if net.hosting {
            let mut hydrated_any = false;
            for (part, sha256, byte_len) in digests {
                let needs_hydrate = self.wb.sheets.iter().any(|sh| {
                    sh.pictures
                        .iter()
                        .any(|p| p.part == *part && p.data.is_none())
                });
                if !needs_hydrate {
                    continue;
                }
                if let Some(bytes) =
                    self.undo.deleted_media(sha256).or_else(|| net.restore_host_undo_media(sha256))
                {
                    if self.wb.hydrate_picture_parts(std::slice::from_ref(part), bytes) > 0 {
                        hydrated_any = true;
                    }
                } else if let Some(pkg) = self.wb.media_package_source() {
                    net.authorize_host_package_media(
                        *sha256,
                        *byte_len,
                        pkg.path,
                        part.clone(),
                        pkg.enc_password,
                    );
                }
            }
            if hydrated_any && let Some(ctx) = ctx {
                ctx.request_repaint();
            }
            return;
        }

        let conn_gen = net.connection_generation();
        let media_supported = net.supports_media_channel();
        let guest_cache = net.guest_media_cache();
        let unhydrated_parts: std::collections::HashSet<String> =
            self.wb.unhydrated_picture_parts().into_iter().collect();
        let mut hydrated_any = false;
        let mut queued_any = false;
        for (part, sha256, byte_len) in digests {
            let missing_mem = self.wb.sheets.iter().any(|sh| {
                sh.pictures
                    .iter()
                    .any(|p| p.part == *part && p.data.is_none())
            });
            if !missing_mem {
                continue;
            }
            if let Some(bytes) = self
                .undo
                .deleted_media(sha256)
                .or_else(|| guest_cache.get_verified(sha256, Some(*byte_len)))
            {
                self.doc.collab.fill_synced_pictures(
                    self.doc_uid,
                    std::slice::from_ref(part),
                    &bytes,
                );
                if self.wb.hydrate_picture_parts(std::slice::from_ref(part), bytes) > 0 {
                    hydrated_any = true;
                }
                continue;
            }
            if unhydrated_parts.contains(part) {
                self.doc.collab.media.enqueue_picture_hydration(
                    conn_gen,
                    media_supported,
                    part.clone(),
                    *sha256,
                    *byte_len,
                    crate::collab_media::MediaPriority::Viewport,
                );
                queued_any = true;
            }
        }
        if queued_any {
            self.pump_guest_media_scheduler(ctx);
        }
        if hydrated_any && let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }

    /// H-19: Prune obsolete pending/failed media entries after live removals on Guest so
    /// deleted pictures/DISPIMG never trigger permanent `Unauthorized` Save-As lockouts.
    fn prune_obsolete_guest_media(&mut self, ctx: Option<&egui::Context>) {
        let mut live_unhydrated_parts = std::collections::HashSet::new();
        for sh in &self.wb.sheets {
            for pic in &sh.pictures {
                if pic.data.is_none() {
                    live_unhydrated_parts.insert(pic.part.clone());
                }
            }
        }
        let has_dynamic_dispimg = sheetcore::cell_images::has_dynamic_dispimg_formulas(&self.wb);
        let live_formula_ids = sheetcore::cell_images::formula_image_ids(&self.wb);
        let (cancelled_reqs, cleared_all_failed) = self.doc.collab.media.prune_unreferenced(
            |part| live_unhydrated_parts.contains(part),
            |id| {
                !self.wb.cell_images.contains_key(id)
                    && (has_dynamic_dispimg || live_formula_ids.contains(id))
            },
            |id| !self.wb.cell_images.contains_key(id),
        );
        if let Some(net) = self.net.as_ref() {
            for req_id in cancelled_reqs {
                net.cancel_media(req_id);
            }
        }
        if cleared_all_failed {
            self.clear_notice_tag("collab_media_failed");
        }
        self.pump_guest_media_scheduler(ctx);
        self.maybe_resume_deferred_media_save();
    }

    fn handle_guest_media_failed(
        &mut self,
        conn_gen: u64,
        req_id: u64,
        sha256: [u8; 32],
        retryable: bool,
        reason: String,
        ctx: Option<&egui::Context>,
    ) {
        let live_unhydrated_parts: std::collections::HashSet<String> = self
            .wb
            .sheets
            .iter()
            .flat_map(|sh| sh.pictures.iter())
            .filter(|p| p.data.is_none())
            .map(|p| p.part.clone())
            .collect();
        let has_dynamic_dispimg = sheetcore::cell_images::has_dynamic_dispimg_formulas(&self.wb);
        let live_formula_ids = sheetcore::cell_images::formula_image_ids(&self.wb);
        let dropped = self.doc.collab.media.drop_if_stale_or_unreferenced(
            conn_gen,
            req_id,
            sha256,
            retryable,
            |part| live_unhydrated_parts.contains(part),
            |id| {
                !self.wb.cell_images.contains_key(id)
                    && (has_dynamic_dispimg || live_formula_ids.contains(id))
            },
            |id| !self.wb.cell_images.contains_key(id),
        );
        if dropped {
            if self.doc.collab.media.failed_count() == 0 {
                self.clear_notice_tag("collab_media_failed");
            }
            self.pump_guest_media_scheduler(ctx);
            self.maybe_resume_deferred_media_save();
            return;
        }
        let permanent = self.doc.collab.media.on_asset_failed_for_req(
            conn_gen,
            req_id,
            sha256,
            retryable,
            reason.clone(),
            std::time::Instant::now(),
        );
        if permanent {
            let failed_n = self.doc.collab.media.failed_count().max(1);
            self.set_notice(NoticeBanner {
                level: NoticeLevel::Warn,
                title: "部分远端图片未能同步".into(),
                detail: format!("有 {failed_n} 项媒体资源拉取失败（{reason}）；重新连接或刷新后可重试。"),
                actions: Vec::new(),
                tag: Some("collab_media_failed"),
                target_doc_uid: Some(self.doc_uid),
            });
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        }
        self.pump_guest_media_scheduler(ctx);
        self.maybe_resume_deferred_media_save();
    }

    fn maybe_resume_deferred_media_save(&mut self) {
        if self.workspace.polling_parked_collab || self.doc.collab.media.has_pending() {
            return;
        }
        let Some(deferred) = self.doc.collab.media.take_deferred_save() else {
            return;
        };
        if deferred.doc_uid != self.doc_uid {
            return;
        }
        if self.doc.collab.media.failed_count() > 0
            || self.tasks.pictures.known(&self.wb) == doc_io::pictures::PictureState::Missing
            || self.doc.collab.media.has_unhydrated_remote_dispimg(&self.wb)
        {
            self.status = "部分远端图片未能同步完成，已取消另存以避免生成缺图工作簿".into();
            return;
        }
        doc_io::save::resume_deferred_media_save(self, deferred.force_dialog, deferred.chosen);
    }
}

#[cfg(test)]
mod frame_budget_tests {
    use super::*;
    use crate::net::NetEvent;
    use sheetcore::sync::{LIVE_OP_BATCH, Op, Peer, ValueWire};

    fn host(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.net = Some(net::host_for_test(1, "A", "frame", "pw").0);
        app.doc.collab.peer = Some(Peer::new(1));
        app.doc.calc.manual_calc = true;
        app
    }

    #[test]
    fn remote_merge_refresh_respects_manual_calculation_and_releases_spill_on_unmerge() {
        use crate::open_formula_tests::recalc_receipts::finish_calculation;
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("net-merge-spill");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        for manual in [false, true] {
            let mut app = host(&ctx);
            app.doc.calc.manual_calc = false;
            app.wb.calc_manual = false;
            for (col, formula) in [(0, "=SEQUENCE(3)"), (3, "=SUM(A1:A3)")] {
                app.wb.fixture_sheet_mut(0).set(
                    0,
                    col,
                    Cell {
                        formula: Some(formula.into()),
                        value: Value::Empty,
                    },
                );
            }
            app.recalc_all_and_deps_adaptive();
            finish_calculation(&mut app, &ctx);
            assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(6.));
            app.doc.calc.manual_calc = manual;
            app.wb.calc_manual = manual;
            for on in [true, false] {
                let rect = (1, 0, 1, 1);
                app.net
                    .as_ref()
                    .unwrap()
                    .inject_event_for_test(NetEvent::Merge {
                        site: 2,
                        sheet: 0,
                        rect,
                        on,
                    });
                app.poll_net();
                assert_eq!(app.wb.sheet(0).merges.contains(&rect), on);
                assert!(!app.undo.can_undo());
                if manual {
                    assert!(app.wb.calc_pending);
                    assert!(!app.tasks.recalc_pending());
                    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(6.));
                } else {
                    finish_calculation(&mut app, &ctx);
                    let s = app.wb.sheet(0);
                    assert_eq!(s.input_state(2, 0).is_spill_tail(), !on);
                    if on {
                        for col in [0, 3] {
                            assert!(sheetcore::formula::is_cached_spill_error(&s.value(0, col)));
                        }
                    } else {
                        assert_eq!(s.value(0, 3), Value::Number(6.));
                    }
                }
            }
        }
    }

    fn inject_rows(app: &SheetApp, rows: usize) {
        let net = app.net.as_ref().unwrap();
        for start in (0..rows).step_by(LIVE_OP_BATCH) {
            let ops = (start..(start + LIVE_OP_BATCH).min(rows)).map(|i| Op {
                sheet: 0, row: i as u32, col: 0, site: 2, ts: i as u64 + 1,
                formula: None, value: ValueWire::Number((i + 1) as f64),
            }).collect();
            net.inject_event_for_test(NetEvent::Ops(ops));
        }
    }

    #[test]
    fn foreground_uses_idle_capacity_and_shares_busy_rooms() {
        let _env = crate::test_env::TestEnv::new("net-frame-share");
        let ctx = egui::Context::default();
        let mut app = host(&ctx);
        for site in [3, 5] {
            app.new_document();
            app.net = Some(net::host_for_test(site, "other", "shared", "pw").0);
            app.doc.collab.peer = Some(Peer::new(site));
            app.doc.calc.manual_calc = true;
        }
        // Isolate throughput from the test machine's speed.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        inject_rows(&app, NET_FRAME_ITEMS);
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(app.doc.collab.peer.as_ref().unwrap().clock, NET_FRAME_ITEMS as u64);

        let burst = |net: &net::Net| {
            for row in 1..=NET_FRAME_MESSAGES as u32 + 1 {
                net.inject_event_for_test(NetEvent::Cursor(sheetcore::sync::Cursor {
                    site: 2, name: String::new(), color: 1, sheet: 0,
                    row, col: 0, end_row: None, end_col: None,
                }));
            }
        };
        burst(app.net.as_ref().unwrap());
        for tab in &app.workspace.tabs[..2] {
            let TabSlot::Parked(doc) = tab else { panic!() };
            burst(doc.core.net.as_ref().unwrap());
        }
        let counts = |app: &SheetApp| {
            let mut parked = [0; 2];
            for (pos, tab) in app.workspace.tabs[..2].iter().enumerate() {
                let TabSlot::Parked(doc) = tab else { panic!() };
                parked[pos] = doc.state.collab.remote[&2].3;
            }
            parked.sort();
            (app.doc.collab.remote[&2].3, parked)
        };
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(counts(&app), (64, [32, 32]));
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(counts(&app), (128, [64, 64]));
        // Only one foreground message left. Both hidden tabs can use the spare capacity.
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(counts(&app), (129, [127, 128]));
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(counts(&app), (129, [129, 129]));
    }

    #[test]
    fn parked_probe_keeps_fifo_and_expires_with_connection() {
        let _env = crate::test_env::TestEnv::new("net-parked-probe");
        let ctx = egui::Context::default();
        let mut app = host(&ctx);
        app.new_document();
        let TabSlot::Parked(doc) = &mut app.workspace.tabs[0] else { panic!() };
        let room = doc.core.net.as_mut().unwrap();
        assert!(!room.parked_frame_ready());
        room.inject_event_for_test(NetEvent::PeerRenamed(2, "first".into()));
        room.inject_event_for_test(NetEvent::PeerRenamed(2, "stale".into()));
        assert!(room.parked_frame_ready());
        assert!(room.parked_frame_ready());
        assert_eq!(room.frame_tail.len(), 1);
        let expired = std::time::Instant::now();
        let output = ctx.run(egui::RawInput::default(), |ctx| app.poll_net_frame_until(ctx, expired));
        assert!(output.viewport_output[&egui::ViewportId::ROOT].repaint_delay.is_zero());
        let TabSlot::Parked(doc) = &mut app.workspace.tabs[0] else { panic!() };
        assert!(doc.state.collab.peers_list.iter().any(|p| p.1 == "first"));
        assert!(doc.core.net.as_mut().unwrap().parked_frame_ready());
        let fresh = net::host_for_test(1, "new", "replacement", "pw").0;
        fresh.inject_event_for_test(NetEvent::PeerRenamed(3, "fresh".into()));
        doc.core.net = Some(fresh);
        app.poll_net_frame_until(&ctx, expired);
        let TabSlot::Parked(doc) = &app.workspace.tabs[0] else { panic!() };
        assert!(doc.state.collab.peers_list.iter().any(|p| p.1 == "fresh"));
        assert!(!doc.state.collab.peers_list.iter().any(|p| p.1 == "stale"));
    }

    #[test]
    fn live_frame_budget_keeps_structural_barrier_fifo_and_schedules_tail() {
        let _env = crate::test_env::TestEnv::new("net-frame-fifo");
        for rows in [NET_FRAME_ITEMS - 1, NET_FRAME_ITEMS, NET_FRAME_ITEMS + 1] {
            let ctx = egui::Context::default();
            let mut app = host(&ctx);
            inject_rows(&app, rows);
            let net = app.net.as_ref().unwrap();
            net.inject_event_for_test(NetEvent::Structural {
                site: 2, sheet: 0, op: sheetcore::structural::Structural::InsertRows { at: 0, n: 1 },
            });
            net.inject_event_for_test(NetEvent::Ops(vec![Op {
                sheet: 0, row: 0, col: 0, site: 2, ts: rows as u64 + 1,
                formula: None, value: ValueWire::Number(-1.0),
            }]));
            // Isolate the item boundary from the CPU speed of the test runner.
            let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let out = ctx.run(egui::RawInput::default(), |ctx| app.poll_net_frame_until(ctx, until));
            assert!(out.viewport_output[&egui::ViewportId::ROOT].repaint_delay.is_zero());
            assert_eq!(app.doc.collab.peer.as_ref().unwrap().clock, rows.min(NET_FRAME_ITEMS) as u64);
            if rows >= NET_FRAME_ITEMS {
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
                assert_eq!(app.wb.sheet(0).value(NET_FRAME_ITEMS as u32, 0), Value::Empty);
            } else {
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
            }
            app.poll_net_frame_until(&ctx, until);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(-1.0));
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(1.0));
            assert_eq!(app.wb.sheet(0).value(rows as u32, 0), Value::Number(rows as f64));
        }
    }

    #[test]
    fn parked_frame_budget_keeps_whole_events_and_full_drain_for_paste() {
        let _env = crate::test_env::TestEnv::new("net-frame-parked");
        let ctx = egui::Context::default();
        let mut app = host(&ctx);
        app.new_document();
        assert_eq!(app.workspace.tabs.len(), 2);
        app.net = Some(net::host_for_test(3, "C", "other", "pw").0);
        app.doc.collab.peer = Some(Peer::new(3));
        app.doc.calc.manual_calc = true;
        let share = NET_FRAME_ITEMS / 2;
        let parked = match &app.workspace.tabs[0] {
            TabSlot::Parked(doc) => doc.core.net.as_ref().unwrap(),
            _ => panic!("first room should be parked"),
        };
        // A single style event must not be split at the budget boundary.
        let mut style = sheetcore::style::CellStyle::default();
        style.bold = true;
        parked.inject_event_for_test(NetEvent::Styles {
            site: 2, snapshot: false,
            items: (0..=share).map(|r| (0, r as u32, 0, style.clone())).collect(),
        });
        parked.inject_event_for_test(NetEvent::PeerRenamed(2, "after-styles".into()));
        inject_rows(&app, NET_FRAME_ITEMS + 1);
        app.poll_net_frame(&ctx);
        assert_eq!(app.wb.sheet(0).value(share as u32, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(share as u32 - 1, 0), Value::Number(share as f64));
        let TabSlot::Parked(doc) = &app.workspace.tabs[0] else { unreachable!() };
        let wb = &doc.core.wb;
        assert!(wb.styles.get(wb.sheet(0).style_of(share as u32, 0)).bold);
        assert!(!doc.state.collab.peers_list.iter().any(|p| p.1 == "after-styles"));
        app.poll_net();
        assert_eq!(app.wb.sheet(0).value(NET_FRAME_ITEMS as u32, 0),
            Value::Number((NET_FRAME_ITEMS + 1) as f64));
        let TabSlot::Parked(doc) = &app.workspace.tabs[0] else { unreachable!() };
        assert!(doc.state.collab.peers_list.iter().any(|p| p.1 == "after-styles"));
    }

    #[test]
    fn expired_frame_keeps_fifo_and_drops_tail_with_connection() {
        let _env = crate::test_env::TestEnv::new("net-frame-deadline");
        let ctx = egui::Context::default();
        let mut app = host(&ctx);
        let limit = NetFrameBudget {
            ctx: &ctx, items: NET_FRAME_ITEMS, messages: NET_FRAME_MESSAGES,
            deadline: std::time::Instant::now(),
        };
        let batch = |s: &str| NetEvent::Error(s.to_owned());
        app.doc.collab.pending_bg_net_events = vec![batch("1"), batch("2"), batch("3")];
        app.dispatch_prefetched(Some(limit));
        assert_eq!(app.status, "1");
        assert_eq!(app.net.as_ref().unwrap().frame_tail.len(), 2);
        app.net.as_ref().unwrap().inject_event_for_test(batch("4"));
        app.poll_net_frame(&ctx);
        assert_eq!(app.status, "4");
        app.doc.collab.pending_bg_net_events = vec![batch("5"), batch("6")];
        app.dispatch_prefetched(Some(limit));
        app.net = Some(net::host_for_test(1, "B", "replacement", "pw").0);
        app.poll_net_frame(&ctx);
        assert_eq!(app.status, "5");
    }

    #[test]
    fn expired_frame_installs_received_snapshot_before_manual_leave() {
        let env = crate::test_env::TestEnv::new("net-frame-join-leave");
        let (mut host, mut guest, done) =
            crate::collaboration::peer_equality_b1_tests::split_initial_file_join(&env.path("intro.xlsx"));
        guest.poll_net();
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(17.0));
        assert!(!guest.doc.collab.joined_doc);
        // The last event starts replay after the frame deadline. Only the
        // handshake may run past the deadline, never the following live event.
        guest.doc.collab.pending_bg_net_events = vec![done, NetEvent::Error("after join".into())];
        guest.poll_net_frame_until(&egui::Context::default(), std::time::Instant::now());
        let live_event_deferred = matches!(guest.net.as_ref().unwrap().frame_tail.front(),
            Some(NetEvent::Error(msg)) if msg == "after join");
        guest.leave_session();
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(91.0));
        assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
        assert!(live_event_deferred);
        host.leave_session();
    }

    #[test]
    fn expired_frame_separates_insert_from_writes_and_coalesces_cursors() {
        let _env = crate::test_env::TestEnv::new("net-frame-insert");
        let ctx = egui::Context::default();
        let mut app = host(&ctx);
        let until = std::time::Instant::now();
        let net = app.net.as_ref().unwrap();
        for row in 0..30 {
            net.inject_event_for_test(NetEvent::Cursor(sheetcore::sync::Cursor {
                site: 2 + row % 2, name: String::new(), color: 1, sheet: 0,
                row, col: 0, end_row: None, end_col: None,
            }));
        }
        inject_rows(&app, 1);
        net.inject_event_for_test(NetEvent::Structural {
            site: 2, sheet: 0, op: sheetcore::structural::Structural::InsertRows { at: 0, n: 1 },
        });
        net.inject_event_for_test(NetEvent::Ops(vec![Op {
            sheet: 0, row: 0, col: 0, site: 2, ts: 2,
            formula: None, value: ValueWire::Number(-1.0),
        }]));
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(app.doc.collab.remote[&2].3, 28);
        assert_eq!(app.doc.collab.remote[&3].3, 29);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(1.0));
        app.poll_net_frame_until(&ctx, until);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(-1.0));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(1.0));
    }

    #[test]
    fn reconnect_gates_edits_and_drops_pre_snapshot_calculations() {
        let _env = crate::test_env::TestEnv::new("net-frame-stale");
        let ctx = egui::Context::default();
        let mut app = host(&ctx);
        app.net.as_mut().unwrap().hosting = false;
        app.doc.collab.room_lost = true;
        app.doc.collab.joined_doc = true;
        app.doc.calc.manual_calc = false;
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        let (tx, rx) = std::sync::mpsc::channel();
        app.doc.calc.bg_recalc_rx = Some(rx);
        let (dep_tx, dep_rx) = std::sync::mpsc::channel();
        app.doc.calc.bg_deps_rx = Some(crate::recalc_sched::DependencyBuild::new(dep_rx, Default::default()));
        let net = app.net.as_ref().unwrap();
        net.inject_event_for_test(NetEvent::Connected);
        net.inject_event_for_test(NetEvent::Welcome { room_id: net.connected_room_id(), peers: vec![], delta_sync: false, clock: 2 });
        net.inject_event_for_test(NetEvent::PreparedSnapshotDone(Box::new({
            let mut sheet = sheetcore::Sheet::new("Sheet1");
            sheet.set(0, 0, Cell { value: Value::Number(20.0), formula: None });
            net::PreparedGuestSnapshot {
                sheets: vec![sheet], styles: Default::default(), has_seed_styles: false,
                merge_ops: vec![], overlay_ops: vec![], prepared_cells: None, max_ts: 2, host_site: 2,
            }
        })));
        let expired = std::time::Instant::now();
        app.poll_net_frame_until(&ctx, expired);
        assert!(!app.doc.collab.joined_doc);
        assert!(!app.doc.collab.in_snapshot);
        let deps = || Box::new(sheetcore::formula::deps::Deps::empty());
        tx.send((app.doc_uid, app.workspace.wb_epoch, app.doc_gen,
            crate::document_tasks::CalculatedSnapshot {
                revisions: vec![app.wb.sheet(0).cell_revision()], workbook: Box::new(app.wb.clone()),
            }, Some(deps()))).unwrap();
        dep_tx.send((app.doc_uid, app.workspace.wb_epoch, app.doc_gen, deps())).unwrap();
        let (manual, receipt) = std::sync::mpsc::channel();
        app.tasks.open_rx = Some(receipt);
        app.tasks.recalc_cancel = Some(Default::default());
        app.tasks.busy = true;
        manual.send(crate::OpenMsg::RecalcedWb(
            Box::new(app.wb.clone()), deps(), app.workspace.wb_epoch, app.doc_gen, true,
        )).unwrap();
        app.poll_net_frame_until(&ctx, expired);
        assert!(app.doc.collab.in_snapshot);
        app.poll_open();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert!(!app.tasks.busy && app.tasks.open_rx.is_none());
        app.recalc_all_async();
        assert!(!app.tasks.busy && app.tasks.open_rx.is_none());
        assert!(app.doc.calc.bg_deps_rx.is_none() && app.doc.calc.bg_recalc_rx.is_none());
        app.poll_net_frame_until(&ctx, expired);
        app.poll_silent_recalc();
        assert!(app.doc.collab.joined_doc && !app.doc.collab.in_snapshot);
        assert!(app.net.as_ref().unwrap().takeover.reconnecting_guest.is_none());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(20.0));
    }

    #[test]
    fn quiet_parked_rooms_recalculate_without_stealing_focus() {
        let _env = crate::test_env::TestEnv::new("net-frame-recalc");
        let ctx = egui::Context::default();
        let mut app = host(&ctx);
        for i in 0..2 {
            if i == 1 {
                app.net = Some(net::host_for_test(3, "B", "other", "pw").0);
                app.doc.collab.peer = Some(Peer::new(3));
            }
            app.doc.calc.manual_calc = false;
            app.wb.calc_manual = false;
            for row in 0..1500 {
                app.wb.sheet_mut(0).set(row, 1, Cell {
                    formula: Some("=A1*2".into()), value: Value::Number(0.0),
                });
            }
            app.set_deps(sheetcore::formula::deps::Deps::build(&app.wb).into());
            app.new_document();
        }
        let uid = app.doc_uid;
        app.status = "foreground".into();
        for slot in &app.workspace.tabs[..2] {
            let TabSlot::Parked(d) = slot else { panic!() };
            d.core.net.as_ref().unwrap().inject_event_for_test(NetEvent::Ops(vec![Op {
                sheet: 0, row: 0, col: 0, site: 2, ts: 7,
                formula: None, value: ValueWire::Number(21.0),
            }]));
        }
        app.poll_net_frame_until(&ctx, std::time::Instant::now());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !app.workspace.tabs[..2].iter().all(|slot| {
            matches!(slot, TabSlot::Parked(d) if d.core.wb.sheet(0).value(1499, 1) == Value::Number(42.0))
        }) {
            assert!(std::time::Instant::now() < end, "quiet rooms never converged");
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.poll_net_frame(&ctx);
        }
        assert_eq!(app.doc_uid, uid);
        assert_eq!(app.status, "foreground");
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    }

    #[test]
    fn control_event_burst_yields_and_keeps_fifo() {
        let _env = crate::test_env::TestEnv::new("net-frame-messages");
        let ctx = egui::Context::default();
        let mut app = host(&ctx);
        for i in 0..=NET_FRAME_MESSAGES {
            app.net.as_ref().unwrap().inject_event_for_test(NetEvent::Error(i.to_string()));
        }
        app.poll_net_frame(&ctx);
        assert_eq!(app.status, (NET_FRAME_MESSAGES - 1).to_string());
        app.poll_net_frame(&ctx);
        assert_eq!(app.status, NET_FRAME_MESSAGES.to_string());
    }
}

#[cfg(test)]
mod overlay_capture_async_tests {
    use super::*;
    use crate::test_env::TestEnv;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn capture_cell_shift_overlay_runs_off_ui_thread_with_pictures_and_coalesces_burst() {
        let env = TestEnv::new("overlay-capture-async");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let mut host = SheetApp::new_with_context(&egui::Context::default(), None);
        host.wb.sheets[0].name = "资产表".into();
        host.doc.calc.manual_calc = true;
        // 构造 2 MiB 图片载荷，验证 poll_net 立即返回且后台完整编码回传、且不受后续 UI 线程改写影响（CoW 隔离）
        let mut pic_bytes = vec![0u8; 2 * 1024 * 1024];
        pic_bytes[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        for (i, b) in pic_bytes[8..].iter_mut().enumerate() {
            *b = ((i * 31 + 17) & 0xFF) as u8;
        }
        host.wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (1, 1, 6, 4),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(Arc::new(pic_bytes.clone())),
            ext: "png".into(),
            name: "图1".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });

        let (net_host, _addr) = net::host_for_test(1, "宿主", "资产表.xlsx", "pw");
        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        net_host.inject_event_for_test(net::NetEvent::CaptureCellShiftOverlay(tx1));
        net_host.inject_event_for_test(net::NetEvent::CaptureCellShiftOverlay(tx2));
        // 旧版访客没有媒体通道，仍由内联快照携带图片字节
        let (tx_inline, rx_inline) = std::sync::mpsc::channel();
        net_host.inject_event_for_test(net::NetEvent::CaptureLegacyInlineOverlay(tx_inline));
        host.net = Some(net_host);

        let started = Instant::now();
        host.poll_net();
        let ui_elapsed = started.elapsed();
        assert!(
            ui_elapsed < Duration::from_millis(500),
            "poll_net 应将 CellShiftOverlay::capture 卸载至后台线程，实际耗时 {ui_elapsed:?}"
        );
        assert!(
            host.wb.calc_manual,
            "poll_net 必须在 CoW 快照前同步 manual_calc 标志"
        );

        // 紧接着在 UI 线程清空图片并改名工作表，验证后台线程持有的 CoW 快照不受污染
        host.wb.sheets[0].pictures.clear();
        host.wb.sheets[0].name = "已改名".into();
        host.wb.calc_manual = false;

        let ov1 = rx1
            .recv_timeout(Duration::from_secs(5))
            .expect("首个 CaptureCellShiftOverlay 请求应异步收到快照");
        let ov2 = rx2
            .recv_timeout(Duration::from_secs(5))
            .expect("同帧合并的第二个 CaptureCellShiftOverlay 请求也应异步收到快照");
        let inline = rx_inline
            .recv_timeout(Duration::from_secs(5))
            .expect("CaptureLegacyInlineOverlay 请求也应异步收到快照");

        for (idx, ov) in [(1, ov1), (2, ov2), (3, inline)] {
            assert!(ov.wire_valid(), "overlay #{idx} 必须通过合法性校验");
            let mut restored = sheetcore::model::Workbook::new_blank();
            assert!(
                ov.apply_to_adopting_sheets(&mut restored),
                "overlay #{idx} apply_to_adopting_sheets 应成功"
            );
            assert!(
                restored.calc_manual,
                "overlay #{idx} 应保留快照时刻 calc_manual=true"
            );
            assert_eq!(
                restored.sheets[0].name, "资产表",
                "overlay #{idx} 不得被 UI 后续改名污染"
            );
            assert_eq!(
                restored.sheets[0].pictures.len(),
                1,
                "overlay #{idx} 应包含完整图片资产"
            );
            let restored_bytes = restored.sheets[0].pictures[0].data.as_deref();
            if idx == 3 {
                assert!(!ov.uses_media_channel());
                assert_eq!(
                    restored_bytes.expect("内联快照应还原图片字节").as_slice(),
                    pic_bytes.as_slice(),
                    "overlay #{idx} 图片字节必须与原图逐字节一致"
                );
                continue;
            }
            // Gen 9 起快照只带内容摘要，字节随后由媒体通道送达（见 collab_media_room_tests）；
            // 摘要必须是清空前那张原图的，且图片保持待拉取状态。
            let manifest = ov.picture_media_manifest().expect("快照应使用媒体通道");
            assert_eq!(manifest.len(), 1, "overlay #{idx} 应登记这张图片");
            let want = sheetcore::pic::MediaDigest::of_bytes(&pic_bytes);
            assert_eq!(manifest[0].part, "xl/media/image1.png");
            assert_eq!(
                (manifest[0].sha256, manifest[0].byte_len, manifest[0].in_memory),
                (want.sha256, want.byte_len, true),
                "overlay #{idx} 摘要必须对应原图，并要求访客从主持人内存拉取"
            );
            assert_eq!(ov.skipped_pictures(), 0);
            assert!(restored_bytes.is_none(), "overlay #{idx} 图片应等待媒体通道送达");
        }

        host.leave_session();
    }
}

#[cfg(test)]
mod ux_safety_collab_tests {
    use super::*;
    use crate::app_state::StatusLevel;
    use eframe::egui;
    use sheetcore::model::{Cell, Value};

    #[test]
    fn remote_structural_warns_only_when_local_undo_stack_was_cleared() {
        let env = crate::test_env::TestEnv::new("ux-safety-remote-undo-clear");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        let mut host = SheetApp::new_with_context(&ctx, None);
        let mut guest = SheetApp::new_with_context(&ctx, None);
        host.workspace.has_open_workbook = true;
        guest.workspace.has_open_workbook = true;
        host.app.prefs.name_onboarded = true;
        guest.app.prefs.name_onboarded = true;

        host.start_host();
        let (host_addr, share_secret) = host.active_share_addr_and_secret();
        let host_addr = host_addr.expect("host should expose active share address");
        guest.dialogs.collab_chart_app.join_addr =
            crate::session_lock::format_share_link(&host_addr, &share_secret);
        guest.join_shared();

        // Wait for live connection & snapshot completion
        for _ in 0..200 {
            host.poll_net();
            guest.poll_net();
            if guest.doc.collab.joined_doc
                && guest.net.as_ref().is_some_and(|n| n.is_live())
                && !guest.doc.collab.in_snapshot
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(guest.doc.collab.joined_doc, "guest must join session");
        assert!(guest.net.as_ref().is_some_and(|n| n.is_live()));

        // Case 1: Guest has EMPTY local undo stack -> remote structural change is Info (does not claim undo cleared)
        guest.undo.clear();
        host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        for _ in 0..80 {
            host.poll_net();
            guest.poll_net();
            if guest.status.contains("插入") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(guest.app.status_level, StatusLevel::Info, "status={}", guest.status);
        assert!(
            !guest.status.contains("本地撤销记录已清空"),
            "本地撤销栈为空时不应误报已清空: {}",
            guest.status
        );

        // Case 2: Guest makes a local edit (undo stack non-empty), wait for edit & lease release to reach host,
        // then host performs structural change -> guest clears undo & emits Warn!
        guest.sel = (2, 0);
        guest.sel_end = (2, 0);
        guest.begin_edit(Some("本地草稿".into()));
        assert!(guest.commit_edit(None));
        assert!(guest.undo.depth().0 > 0, "访客应有本地撤销记录");
        for _ in 0..100 {
            host.poll_net();
            guest.poll_net();
            if host.wb.sheet(0).value(2, 0) == Value::Text("本地草稿".into())
                && host.doc.collab.locks.is_empty()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        for _ in 0..120 {
            host.poll_net();
            guest.poll_net();
            if guest.status.contains("本地撤销记录已清空") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            guest.undo.depth(),
            (0, 0),
            "远端结构改动后应清空本地撤销栈 (host.status={}, guest.status={})",
            host.status,
            guest.status
        );
        assert_eq!(
            guest.app.status_level,
            StatusLevel::Warn,
            "清空非空撤销栈必须发出 Warn 级别提示: {}",
            guest.status
        );
        assert!(
            guest.status.contains("本地撤销记录已清空"),
            "状态文本必须明确告知本地撤销记录已清空: {}",
            guest.status
        );

        // Case 3: Gen 5 collaborative chart insert/undo syncs cleanly via RoomTx, while
        // non-undoable structural blank row delete still must not claim Ctrl+Z.
        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        host.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(20.0), formula: None });
        let ch = sheetcore::chart_write::chart_from_selection(
            host.wb.sheet(0),
            &host.wb.sheet(0).name,
            (0, 0, 1, 0),
            "测试图",
            sheetcore::charts::ChartKind::Column,
        );
        let idx = host.insert_chart_in_memory(ch).expect("应允许主持人插入图表");
        for _ in 0..120 {
            host.poll_net();
            guest.poll_net();
            if host.wb.sheet(0).charts.len() == 1 && guest.wb.sheet(0).charts.len() == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(host.wb.sheet(0).charts.len(), 1);
        assert_eq!(guest.wb.sheet(0).charts.len(), 1);
        assert!(host.apply_undo(false), "Gen 5 协同图表插入应支持 RoomTx 撤销");
        for _ in 0..120 {
            host.poll_net();
            guest.poll_net();
            if host.wb.sheet(0).charts.is_empty() && guest.wb.sheet(0).charts.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(host.wb.sheet(0).charts.is_empty());
        assert!(guest.wb.sheet(0).charts.is_empty());
        assert!(host.apply_undo(true), "Gen 5 协同图表插入应支持 RoomTx 重做");
        for _ in 0..120 {
            host.poll_net();
            guest.poll_net();
            if host.wb.sheet(0).charts.len() == 1 && guest.wb.sheet(0).charts.len() == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        host.delete_chart_at(idx);
        for _ in 0..120 {
            host.poll_net();
            guest.poll_net();
            if host.wb.sheet(0).charts.is_empty() && guest.wb.sheet(0).charts.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(host.wb.sheet(0).charts.is_empty());
        assert!(guest.wb.sheet(0).charts.is_empty());

        // Gen 6 collab: deleting a single blank row routes through reversible RoomTxPatch::AxisStructural
        // (host & guest equal, Ctrl+Z undoable across the room).
        host.wb.sheet_mut(0).set(10, 0, Cell { value: Value::Number(1.0), formula: None });
        host.wb.sheet_mut(0).set(12, 0, Cell { value: Value::Number(2.0), formula: None });
        host.broadcast_cells(&[(0, 10, 0), (0, 12, 0)]);
        for _ in 0..120 {
            host.poll_net();
            guest.poll_net();
            if guest.wb.sheet(0).value(12, 0) == Value::Number(2.0) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        host.sel = (10, 0);
        host.sel_end = (12, 0);
        host.delete_empty_rows_in_sel();
        for _ in 0..120 {
            host.poll_net();
            guest.poll_net();
            if host.wb.sheet(0).value(11, 0) == Value::Number(2.0)
                && guest.wb.sheet(0).value(11, 0) == Value::Number(2.0)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(host.wb.sheet(0).value(11, 0), Value::Number(2.0));
        assert_eq!(guest.wb.sheet(0).value(11, 0), Value::Number(2.0));

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn explicit_status_warn_tags_on_missing_source_and_disconnected_ops() {
        let _env = crate::test_env::TestEnv::new("ux-safety-explicit-status-tags");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 1. Missing sheet source in csv_import.rs -> explicit Warn + recorded in status_history
        let target = crate::sheet_edit_target::SheetEditTarget::current(&app, (0, 0));
        app.start_sheet_link("不存在的表!A1:B2", target);
        assert_eq!(app.app.status_level, StatusLevel::Warn);
        assert!(app.status.contains("找不到来源表"));
        assert!(
            app.app
                .status_history
                .back()
                .is_some_and(|e| e.level == StatusLevel::Warn && e.text.contains("找不到来源表"))
        );

        // 2. Disconnected object edit in chart_ui.rs -> explicit Warn
        app.doc.collab.room_lost = true;
        assert!(!app.object_edit_allowed("插入图表"));
        assert_eq!(app.app.status_level, StatusLevel::Warn);
        assert!(app.status.contains("协作连接中断"));

        // 3. Disconnected axis drag in layout_drag.rs -> explicit Warn
        app.interaction.col_drag = Some(crate::AxisDrag {
            targets: std::sync::Arc::from([(0u32, 80.0f32)]),
            anchor: 0,
            start_pos: 0.0,
            start_size: 80.0,
            preview: Some((120.0, std::sync::Arc::new(app.wb.sheet(0).cols.clone()))),
            unhiding: false,
        });
        app.finish_axis_drag(true);
        assert_eq!(app.app.status_level, StatusLevel::Warn);
        assert!(app.status.contains("协作连接中断"));
    }

    #[test]
    fn style_palette_event_large_batch_applies_and_enforces_protection_identically() {
        let _env = crate::test_env::TestEnv::new("style-palette-event-batch");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.net = Some(net::host_for_test(1, "Host", "pal", "pw").0);
        app.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
        app.doc.calc.manual_calc = true;

        // 1. Unprotected sheet: 2,048 cells using a 2-entry palette apply cleanly with O(palette) interning.
        let s_bold = sheetcore::style::CellStyle { bold: true, ..Default::default() };
        let s_italic = sheetcore::style::CellStyle { italic: true, ..Default::default() };
        let items: Vec<(u32, u32, u16)> = (0..2_048u32)
            .map(|r| (r, 0, (r % 2) as u16))
            .collect();
        app.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::StylePalette {
            site: 2,
            sheet: 0,
            palette: vec![s_bold.clone(), s_italic.clone()],
            items,
            snapshot: false,
        });
        app.poll_net();
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 0)).italic);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(2047, 0)).italic);

        // 2. Protected sheet allowing FormatCells must still strip unauthorized locked/hidden changes.
        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.sheet = true;
        prot.perms.format_cells = true;
        app.wb.sheets[0].protection = Some(prot);
        let mut unlock_attempt = sheetcore::style::CellStyle::default();
        unlock_attempt.bold = true;
        unlock_attempt.locked = false;
        unlock_attempt.hidden = true;
        app.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::StylePalette {
            site: 2,
            sheet: 0,
            palette: vec![unlock_attempt],
            items: vec![(0, 1, 0), (1, 1, 0)],
            snapshot: false,
        });
        app.poll_net();
        let applied = app.wb.styles.get(app.wb.sheet(0).style_of(0, 1));
        assert!(applied.bold);
        assert!(applied.locked, "guest cannot clear locked bit on protected sheet");
        assert!(!applied.hidden, "guest cannot set hidden bit on protected sheet");
    }

    #[test]
    fn overlay_cache_hit_and_single_flight_coalescing_across_concurrent_joiners() {
        let env = crate::test_env::TestEnv::new("p0-11-overlay-cache-single-flight");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        let mut host = SheetApp::new_with_context(&ctx, None);
        host.workspace.has_open_workbook = true;
        host.workspace.show_start = false;
        host.app.prefs.name_onboarded = true;
        host.wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: Value::Text("seed-title".into()),
                ..Default::default()
            },
        );
        host.wb.sheets[0].merges.push((0, 0, 0, 2));
        host.start_host();

        let (host_addr, share_secret) = host.active_share_addr_and_secret();
        let host_addr = host_addr.expect("host addr");
        let link = crate::session_lock::format_share_link(&host_addr, &share_secret);

        let connect_guest = |host: &mut SheetApp, name: &str| -> Box<SheetApp> {
            let mut g = SheetApp::new_with_context(&ctx, None);
            g.workspace.has_open_workbook = true;
            g.workspace.show_start = false;
            g.app.prefs.name_onboarded = true;
            g.app.my_name = name.into();
            g.dialogs.collab_chart_app.join_addr = link.clone();
            g.join_shared();
            for _ in 0..250 {
                host.poll_net();
                g.poll_net();
                if g.doc.collab.joined_doc
                    && g.net.as_ref().is_some_and(|n| n.is_live())
                    && !g.doc.collab.in_snapshot
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(g.doc.collab.joined_doc, "guest {name} must join cleanly");
            g
        };

        // 1. Seeded cache hit: two sequential joiners must hit the seeded PreparedOverlayIntro
        //    with ZERO UI-thread CaptureCellShiftOverlay requests and only 1 JSON/hex encode.
        let mut g1 = connect_guest(&mut host, "Guest1");
        let mut g2 = connect_guest(&mut host, "Guest2");
        assert!(g1.wb.sheet(0).merges.contains(&(0, 0, 0, 2)));
        assert!(g2.wb.sheet(0).merges.contains(&(0, 0, 0, 2)));
        let (cap_reqs, hits, _coalesced, enc_calls) =
            host.net.as_ref().unwrap().overlay_cache_metrics_for_test();
        assert_eq!(cap_reqs, 0, "seeded overlay cache must serve joiners with 0 UI captures");
        assert!(hits >= 2, "expected >= 2 cache hits, got {hits}");
        assert_eq!(enc_calls, 1, "PreparedOverlayIntro must encode overlay wire frames once");
        g1.leave_session();
        g2.leave_session();

        // 2. Single-flight coalescing on cache miss: bump overlay_rev via a merge edit (cache miss),
        //    then launch 5 concurrent raw Net joiners while delaying the single UI CaptureCellShiftOverlay
        //    reply briefly so all concurrent joiners coalesce onto ONE capture & ONE encode.
        host.wb.sheets[0].merges.push((2, 0, 2, 3));
        host.net
            .as_ref()
            .unwrap()
            .broadcast_merge(0, (2, 0, 2, 3), true);
        host.sync_host_overlay_fingerprints();

        let join_addr = host_addr.clone();
        let join_pw = share_secret.clone();
        let join_barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
        let mut join_handles = Vec::new();
        for idx in 0..5usize {
            let addr = join_addr.clone();
            let pw = join_pw.clone();
            let bar = join_barrier.clone();
            join_handles.push(std::thread::spawn(move || {
                bar.wait();
                let guest_net = net::join(
                    (100 + idx) as u32,
                    format!("Burst{idx}"),
                    String::new(),
                    &addr,
                    pw,
                )
                .unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
                let mut got_merge = false;
                let mut joined = false;
                while std::time::Instant::now() < deadline {
                    while let Ok(ev) = guest_net.events.try_recv() {
                        match ev {
                            net::NetEvent::CellShiftOverlay { overlay, .. } => {
                                let mut probe = sheetcore::model::Workbook::new_blank();
                                let _ = overlay.apply_to(&mut probe);
                                if probe.sheet(0).merges.contains(&(2, 0, 2, 3)) {
                                    got_merge = true;
                                }
                            }
                            net::NetEvent::SnapshotDone
                            | net::NetEvent::PreparedSnapshotDone(_)
                            | net::NetEvent::DeltaSnapshotDone(_) => {
                                joined = true;
                            }
                            net::NetEvent::Denied(e) => {
                                panic!("concurrent joiner Burst{idx} denied: {e}");
                            }
                            _ => {}
                        }
                    }
                    if joined && got_merge {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                guest_net.shutdown();
                assert!(joined && got_merge, "Burst{idx}: joined={joined} got_merge={got_merge}");
            }));
        }

        // Wait for a real follower before serving the leader. On a loaded machine
        // connection setup can consume the entire first 120 ms before a second
        // joiner arrives. A subsequent cache hit would not exercise coalescing.
        let wait_start = std::time::Instant::now();
        while wait_start.elapsed() < std::time::Duration::from_secs(3) {
            let (reqs, _, coalesced, _) =
                host.net.as_ref().unwrap().overlay_cache_metrics_for_test();
            if reqs >= 1 && coalesced >= 2 {
                break;
            }
            if reqs >= 1 && coalesced >= 1
                && wait_start.elapsed() >= std::time::Duration::from_millis(120)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for _ in 0..300 {
            host.poll_net();
            if join_handles.iter().all(|h| h.is_finished()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for h in join_handles {
            h.join().unwrap();
        }
        let (reqs_after_burst, hits_after_burst, coalesced_after_burst, enc_after_burst) =
            host.net.as_ref().unwrap().overlay_cache_metrics_for_test();
        assert_eq!(
            reqs_after_burst, 1,
            "5 concurrent joiners on cache miss must coalesce into at most 1 UI capture (got {reqs_after_burst})"
        );
        assert!(
            coalesced_after_burst >= 1,
            "concurrent joiners must wait on leader flight (coalesced={coalesced_after_burst}, hits={hits_after_burst})"
        );
        assert_eq!(
            enc_after_burst, 1,
            "coalesced burst must serialize/prepare overlay wire frames exactly once"
        );

        // 3. Subsequent sequential joiner hits the freshly populated cache with 0 extra captures/encodes.
        let mut g_after = connect_guest(&mut host, "GuestAfterBurst");
        assert!(g_after.wb.sheet(0).merges.contains(&(2, 0, 2, 3)));
        let (reqs_final, hits_final, _, enc_final) =
            host.net.as_ref().unwrap().overlay_cache_metrics_for_test();
        assert_eq!(reqs_final, 1, "post-burst joiner must hit cache with 0 extra UI captures");
        assert!(hits_final > hits_after_burst);
        assert_eq!(enc_final, 1, "post-burst cache hit must reuse pre-encoded Arc frames");

        g_after.leave_session();
        host.leave_session();
    }

    #[test]
    fn plain_cell_edits_during_join_capture_do_not_abort_or_retry_intro() {
        let env = crate::test_env::TestEnv::new("p0-11-plain-edits-no-abort");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        let mut host = SheetApp::new_with_context(&ctx, None);
        host.workspace.has_open_workbook = true;
        host.workspace.show_start = false;
        host.app.prefs.name_onboarded = true;
        host.wb.dirty = true;
        host.start_host();

        let (host_addr, share_secret) = host.active_share_addr_and_secret();
        let host_addr = host_addr.expect("host addr");

        // Trigger one cache miss via a merge edit so the joining client invokes CaptureCellShiftOverlay.
        host.wb.sheets[0].merges.push((1, 0, 1, 1));
        host.net
            .as_ref()
            .unwrap()
            .broadcast_merge(0, (1, 0, 1, 1), true);
        host.sync_host_overlay_fingerprints();

        let joiner = std::thread::spawn(move || {
            let guest_net = net::join(
                77,
                "ActiveEditGuest".into(),
                String::new(),
                &host_addr,
                share_secret,
            )
            .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            let mut got_overlay = false;
            let mut got_snapshot_end = false;
            let mut saw_plain_edit = false;
            while std::time::Instant::now() < deadline {
                while let Ok(ev) = guest_net.events.try_recv() {
                    match ev {
                        net::NetEvent::CellShiftOverlay { overlay, .. } => {
                            let mut probe = sheetcore::model::Workbook::new_blank();
                            let _ = overlay.apply_to(&mut probe);
                            if probe.sheet(0).merges.contains(&(1, 0, 1, 1)) {
                                got_overlay = true;
                            }
                        }
                        net::NetEvent::Ops(ops) => {
                            if ops.iter().any(|op| {
                                op.sheet == 0
                                    && op.row == 11
                                    && op.col == 0
                                    && op.value == sheetcore::sync::ValueWire::Number(110.0)
                            }) {
                                saw_plain_edit = true;
                            }
                        }
                        net::NetEvent::SnapshotDone
                        | net::NetEvent::PreparedSnapshotDone(_)
                        | net::NetEvent::DeltaSnapshotDone(_) => {
                            got_snapshot_end = true;
                        }
                        net::NetEvent::Denied(e) => {
                            panic!("plain edits must never reject joiner: {e}");
                        }
                        _ => {}
                    }
                }
                if got_overlay && got_snapshot_end && saw_plain_edit {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            guest_net.shutdown();
            assert!(
                got_overlay && got_snapshot_end && saw_plain_edit,
                "got_overlay={got_overlay} got_snapshot_end={got_snapshot_end} saw_plain_edit={saw_plain_edit}"
            );
        });

        // Intercept CaptureCellShiftOverlay directly from Net before replying, pump 12 plain cell
        // value edits that advance `wm.seq` while capture is in-flight, then reply with overlay.
        let mut capture_tx = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while capture_tx.is_none() && std::time::Instant::now() < deadline {
            while let Ok(ev) = host.net.as_ref().unwrap().events.try_recv() {
                if let net::NetEvent::CaptureCellShiftOverlay(tx) = ev {
                    capture_tx = Some(tx);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let tx = capture_tx.expect("host must emit CaptureCellShiftOverlay on cache miss");

        let host_net = host.net.as_ref().unwrap();
        let peer = host.doc.collab.peer.as_mut().unwrap();
        for r in 0..12u32 {
            let cell = sheetcore::model::Cell {
                value: Value::Number((r as f64) * 10.0),
                ..Default::default()
            };
            host.wb.sheets[0].set(r, 0, cell.clone());
            let op = peer.local_set_shared(0, r, 0, &cell);
            host_net.broadcast_ops(vec![(*op).clone()]);
        }
        host_net.note_app_overlay_captured(&host.wb, host.doc.calc.manual_calc);
        let _ = tx.send(sheetcore::cell_shift_patch::CellShiftOverlay::capture(&host.wb));

        joiner.join().unwrap();
        let (cap_reqs, _, _, _) = host.net.as_ref().unwrap().overlay_cache_metrics_for_test();
        assert_eq!(
            cap_reqs, 1,
            "12 plain cell edits during capture must NOT trigger any retry (cap_reqs={cap_reqs})"
        );
        host.leave_session();
    }

    #[test]
    fn structural_chart_cf_merge_and_style_edits_invalidate_overlay_cache_immediately() {
        let env = crate::test_env::TestEnv::new("p0-11-overlay-cache-invalidation");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        let mut host = SheetApp::new_with_context(&ctx, None);
        host.workspace.has_open_workbook = true;
        host.workspace.show_start = false;
        host.app.prefs.name_onboarded = true;
        host.wb.dirty = true;
        host.wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: Value::Number(10.0),
                ..Default::default()
            },
        );
        host.start_host();

        let (host_addr, share_secret) = host.active_share_addr_and_secret();
        let host_addr = host_addr.expect("host addr");
        let link = crate::session_lock::format_share_link(&host_addr, &share_secret);

        let join_snapshot = |host: &mut SheetApp, name: &str| -> Box<SheetApp> {
            let mut g = SheetApp::new_with_context(&ctx, None);
            g.workspace.has_open_workbook = true;
            g.workspace.show_start = false;
            g.app.prefs.name_onboarded = true;
            g.app.my_name = name.into();
            g.dialogs.collab_chart_app.join_addr = link.clone();
            g.join_shared();
            for _ in 0..250 {
                host.poll_net();
                g.poll_net();
                if g.doc.collab.joined_doc
                    && g.net.as_ref().is_some_and(|n| n.is_live())
                    && !g.doc.collab.in_snapshot
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(g.doc.collab.joined_doc, "guest {name} failed to join");
            g
        };

        // 1. Merge invalidates cache immediately.
        host.wb.sheets[0].merges.push((0, 0, 0, 1));
        host.net
            .as_ref()
            .unwrap()
            .broadcast_merge(0, (0, 0, 0, 1), true);
        host.sync_host_overlay_fingerprints();
        let mut g_merge = join_snapshot(&mut host, "GMerge");
        assert!(g_merge.wb.sheet(0).merges.contains(&(0, 0, 0, 1)));
        g_merge.leave_session();

        // 2. Chart edit invalidates cache immediately via app overlay fingerprint.
        let chart = sheetcore::charts::Chart {
            title: "营收趋势".into(),
            kind: sheetcore::charts::ChartKind::Bar,
            anchor: (1, 2, 10, 7),
            ..Default::default()
        };
        host.wb.sheets[0].charts.push(chart);
        host.sync_host_overlay_fingerprints();
        let mut g_chart = join_snapshot(&mut host, "GChart");
        assert_eq!(g_chart.wb.sheet(0).charts.len(), 1);
        assert_eq!(g_chart.wb.sheet(0).charts[0].title, "营收趋势");
        g_chart.leave_session();

        // 3. Conditional Formatting (CF) edit invalidates cache immediately.
        let dxf_idx = host.wb.sheets[0].cf.dxfs.len();
        host.wb.sheets[0].cf.dxfs.push(sheetcore::cf::Dxf {
            bold: true,
            ..Default::default()
        });
        host.wb.sheets[0].cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 5, 0)],
            rules: vec![sheetcore::cf::CfRule {
                kind: sheetcore::cf::CfKind::CellIs {
                    op: sheetcore::cf::CfOp::Greater,
                    a: "5".into(),
                    b: String::new(),
                    dxf: dxf_idx,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        host.sync_host_overlay_fingerprints();
        let mut g_cf = join_snapshot(&mut host, "GCF");
        assert_eq!(g_cf.wb.sheet(0).cf.blocks.len(), 1);
        g_cf.leave_session();

        // 4. Style edit invalidates cache immediately.
        let bold_style = sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        };
        let sid = host.wb.styles.intern(bold_style.clone());
        host.wb.sheets[0].set_style(0, 0, sid);
        host.net
            .as_ref()
            .unwrap()
            .broadcast_style(0, vec![(0, 0, bold_style)]);
        host.sync_host_overlay_fingerprints();
        let mut g_style = join_snapshot(&mut host, "GStyle");
        assert!(g_style.wb.styles.get(g_style.wb.sheet(0).style_of(0, 0)).bold);
        g_style.leave_session();

        // 5. Structural row insert invalidates cache and shifts existing cell/merge/CF cleanly.
        host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        host.sync_host_overlay_fingerprints();
        let mut g_struct = join_snapshot(&mut host, "GStruct");
        assert_eq!(g_struct.wb.sheet(0).value(1, 0), Value::Number(10.0));
        assert!(g_struct.wb.sheet(0).merges.contains(&(1, 0, 1, 1)));
        g_struct.leave_session();

        // 6. Control check: plain cell value edit on already-dirty workbook does NOT invalidate
        //    the overlay cache (0 extra UI captures), while the joiner still sees the new value.
        let (reqs_before_plain, hits_before_plain, _, _) =
            host.net.as_ref().unwrap().overlay_cache_metrics_for_test();
        let plain_cell = sheetcore::model::Cell {
            value: Value::Number(999.0),
            ..Default::default()
        };
        host.wb.sheets[0].set(8, 2, plain_cell.clone());
        let op = host
            .doc
            .collab
            .peer
            .as_mut()
            .unwrap()
            .local_set_shared(0, 8, 2, &plain_cell);
        host.net
            .as_ref()
            .unwrap()
            .broadcast_ops(vec![(*op).clone()]);
        host.sync_host_overlay_fingerprints();

        let mut g_plain = join_snapshot(&mut host, "GPlainHit");
        assert_eq!(g_plain.wb.sheet(0).value(8, 2), Value::Number(999.0));
        assert_eq!(g_plain.wb.sheet(0).charts.len(), 1);
        let (reqs_after_plain, hits_after_plain, _, _) =
            host.net.as_ref().unwrap().overlay_cache_metrics_for_test();
        assert_eq!(
            reqs_after_plain, reqs_before_plain,
            "plain cell edit must reuse cached overlay with 0 extra UI captures"
        );
        assert!(hits_after_plain > hits_before_plain);

        g_plain.leave_session();
        host.leave_session();
    }

    #[test]
    fn incremental_remember_saved_inputs_reuses_unchanged_sheets_and_matches_full_snapshot() {
        let _env = crate::test_env::TestEnv::new("incremental-remember-saved-inputs");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S1".into();
        wb.sheets.push(sheetcore::Sheet::new("S2"));
        wb.sheets.push(sheetcore::Sheet::new("S3"));
        wb.sheets.push(sheetcore::Sheet::new("S4"));

        for (si, sh) in wb.sheets.iter_mut().enumerate() {
            sh.set(
                0,
                0,
                sheetcore::model::Cell {
                    value: Value::Number((si + 1) as f64 * 100.0),
                    formula: None,
                },
            );
            let sid = wb.styles.intern(sheetcore::style::CellStyle {
                bold: si % 2 == 0,
                ..Default::default()
            });
            sh.set_style(0, 0, sid);
            sh.notes.insert(
                sheetcore::model::CellRef::new(0, 0),
                sheetcore::notes::Note {
                    r: 0,
                    c: 0,
                    author: "A".into(),
                    text: format!("note-{si}"),
                },
            );
            sh.hyperlinks.insert(
                (0, 0),
                sheetcore::hyperlinks::Hyperlink {
                    target: format!("https://example.invalid/{si}"),
                    external: true,
                    ..Default::default()
                },
            );
        }

        let (host_net, _) = net::host_for_test(1, "Host", "SavedCache", "pw");
        let addr = format!("127.0.0.1:{}", host_net.port);
        let mut guest_net =
            net::join(2, "Guest".into(), "SavedCache".into(), &addr, "pw".into()).unwrap();

        // 1. Initial checkpoint builds all 4 sheets.
        guest_net.remember_saved_inputs(&wb);
        assert_eq!(guest_net.takeover.saved.len(), 4);
        assert_eq!(guest_net.takeover.saved_rebuilds, 4);
        assert_eq!(guest_net.takeover.saved_reuses, 0);
        assert_eq!(guest_net.takeover.saved_meta_updates, 0);

        // 2. Repeated checkpoint with zero changes reuses all 4 sheets with 0 rebuilds.
        let s2_cell_ver = guest_net.takeover.saved[1].cell_version().clone();
        let s3_cell_ver = guest_net.takeover.saved[2].cell_version().clone();
        guest_net.remember_saved_inputs(&wb);
        assert_eq!(guest_net.takeover.saved_rebuilds, 4);
        assert_eq!(guest_net.takeover.saved_reuses, 4);
        assert_eq!(guest_net.takeover.saved_meta_updates, 0);
        assert_eq!(guest_net.takeover.saved[1].cell_version(), &s2_cell_ver);
        assert_eq!(guest_net.takeover.saved[2].cell_version(), &s3_cell_ver);

        // 3. Edit ONLY S1's cell value -> ONLY S1 rebuilds; S2..S4 are reused untouched.
        wb.sheets[0].set(
            1,
            0,
            sheetcore::model::Cell {
                value: Value::Number(123.0),
                formula: None,
            },
        );
        guest_net.remember_saved_inputs(&wb);
        assert_eq!(
            guest_net.takeover.saved_rebuilds, 5,
            "only modified sheet S1 should rebuild"
        );
        assert_eq!(
            guest_net.takeover.saved_reuses, 7,
            "3 untouched sheets (S2..S4) must be reused"
        );
        assert_eq!(guest_net.takeover.saved_meta_updates, 0);
        assert_eq!(guest_net.takeover.saved[0].value(1, 0), Value::Number(123.0));

        // 4. Edit ONLY S2's note + hyperlink + row style + sheet name (no cell/style-page mutation)
        //    -> S2 updates metadata in place without rebuilding Store/CellStyles; S1, S3, S4 reuse.
        wb.sheets[1].name = "S2_Renamed".into();
        wb.sheets[1].notes.insert(
            sheetcore::model::CellRef::new(0, 1),
            sheetcore::notes::Note {
                r: 0,
                c: 1,
                author: "B".into(),
                text: "updated-note".into(),
            },
        );
        wb.sheets[1].hyperlinks.insert(
            (0, 1),
            sheetcore::hyperlinks::Hyperlink {
                target: "https://example.invalid/new".into(),
                external: true,
                ..Default::default()
            },
        );
        let italic_sid = wb.styles.intern(sheetcore::style::CellStyle {
            italic: true,
            ..Default::default()
        });
        wb.sheets[1].row_styles.insert(2, italic_sid);
        guest_net.remember_saved_inputs(&wb);
        assert_eq!(
            guest_net.takeover.saved_rebuilds, 5,
            "metadata-only edit must not trigger Store/CellStyles rebuild"
        );
        assert_eq!(guest_net.takeover.saved_meta_updates, 1);
        assert_eq!(guest_net.takeover.saved_reuses, 10);
        assert_eq!(guest_net.takeover.saved[1].name, "S2_Renamed");
        assert!(guest_net.takeover.saved[1]
            .notes
            .contains_key(&sheetcore::model::CellRef::new(0, 1)));
        assert!(guest_net.takeover.saved[1].hyperlinks.contains_key(&(0, 1)));
        assert_eq!(guest_net.takeover.saved[1].row_styles.get(&2), Some(&italic_sid));

        // 5. Sheet topology change: delete S1, swap S3/S4, add S5.
        //    Unchanged surviving sheets (S2_Renamed, S4, S3) must reuse by identity; only S5 rebuilds.
        let _removed = wb.sheets.remove(0);
        wb.sheets.swap(1, 2); // now [S2_Renamed, S4, S3]
        let mut s5 = sheetcore::Sheet::new("S5");
        s5.set(
            0,
            0,
            sheetcore::model::Cell {
                value: Value::Number(500.0),
                formula: None,
            },
        );
        wb.sheets.push(s5);
        guest_net.remember_saved_inputs(&wb);
        assert_eq!(
            guest_net.takeover.saved_rebuilds, 6,
            "only newly added S5 should rebuild after reorder/delete/add"
        );
        assert_eq!(
            guest_net.takeover.saved_reuses, 13,
            "surviving unchanged sheets must be reused by identity across reorder/delete/add"
        );
        assert_eq!(
            guest_net
                .takeover
                .saved
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["S2_Renamed", "S4", "S3", "S5"]
        );

        // 6. Parity with full snapshot for takeover/reconnect `covers_pending_edits`:
        //    capture an independent full baseline at the exact same checkpoint, then apply local
        //    unsaved edits across cells, cleared cells, styles, and notes.
        let full_baseline: Vec<sheetcore::Sheet> =
            wb.sheets.iter().map(capture_saved_sheet_inputs).collect();
        let lagging_wb = wb.clone();

        wb.sheets[0].set(
            2,
            0,
            sheetcore::model::Cell {
                value: Value::Number(777.0),
                formula: None,
            },
        );
        wb.sheets[0].notes.insert(
            sheetcore::model::CellRef::new(2, 0),
            sheetcore::notes::Note {
                r: 2,
                c: 0,
                author: "G".into(),
                text: "unsaved-note".into(),
            },
        );
        wb.sheets[0].notes_dirty = true;
        wb.sheets[1].remove(0, 0);
        wb.sheets[1].cleared.insert(sheetcore::model::CellRef::new(0, 0));
        let style2 = wb.styles.intern(sheetcore::style::CellStyle {
            underline: true,
            ..Default::default()
        });
        wb.sheets[2].set_style(0, 0, style2);
        wb.sheets[2].style_edits.insert(sheetcore::model::CellRef::new(0, 0));
        wb.sheets[2].styles_dirty = true;
        wb.dirty = true;

        let covering_overlay = sheetcore::cell_shift_patch::CellShiftOverlay::capture(&wb);
        let lagging_overlay = sheetcore::cell_shift_patch::CellShiftOverlay::capture(&lagging_wb);

        assert_eq!(
            covering_overlay.covers_pending_edits(&wb, &wb.sheets, &guest_net.takeover.saved),
            covering_overlay.covers_pending_edits(&wb, &wb.sheets, &full_baseline),
            "incremental saved cache must match full snapshot when successor covers all edits"
        );
        assert!(
            covering_overlay.covers_pending_edits(&wb, &wb.sheets, &guest_net.takeover.saved),
            "covering successor must be accepted"
        );
        assert_eq!(
            lagging_overlay.covers_pending_edits(&wb, &lagging_wb.sheets, &guest_net.takeover.saved),
            lagging_overlay.covers_pending_edits(&wb, &lagging_wb.sheets, &full_baseline),
            "incremental saved cache must match full snapshot when successor misses edits"
        );
        assert!(
            !lagging_overlay.covers_pending_edits(&wb, &lagging_wb.sheets, &guest_net.takeover.saved),
            "lagging successor missing unsaved edits must be rejected"
        );

        guest_net.shutdown();
        host_net.shutdown();
    }

    fn open_shared_pair_for_sync_tests(
        env: &crate::test_env::TestEnv,
        ctx: &egui::Context,
        file_name: &str,
        two_sheets: bool,
    ) -> (std::path::PathBuf, Box<SheetApp>, Box<SheetApp>) {
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let path = env.path(file_name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut initial = Workbook::new_blank();
        initial.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: Value::Text("Header".into()),
                formula: None,
            },
        );
        for r in 1..=4u32 {
            initial.sheets[0].set(
                r,
                0,
                sheetcore::model::Cell {
                    value: Value::Number(f64::from(5 - r)),
                    formula: None,
                },
            );
            initial.sheets[0].set(
                r,
                1,
                sheetcore::model::Cell {
                    value: Value::Text(format!("row-{r}").into()),
                    formula: None,
                },
            );
        }
        if two_sheets {
            initial.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
        }
        sheetcore::xlsx::save_atomic(&path, &initial).unwrap();
        session_lock::set_dir_marked_shared(&path, true).unwrap();

        let open_peer = |name: &str| {
            let mut p = SheetApp::new_with_context(ctx, None);
            p.app.my_name = name.into();
            p.workspace.has_open_workbook = true;
            p.workspace.show_start = false;
            p.app.autosave = false;
            p.app.prefs.autosave = false;
            p.app.prefs.autorecover = true;
            p.app.prefs.autorecover_secs = 10;
            p.wb = sheetcore::xlsx::load(&path).unwrap();
            p.doc.calc.deps = sheetcore::formula::deps::Deps::build(&p.wb).into();
            p.doc.calc.deps_built = true;
            p.try_auto_join();
            p
        };
        let mut host = open_peer("host");
        let mut guest = open_peer("guest");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            for p in [&mut host, &mut guest] {
                p.poll_net();
                p.drain_collab_outbox_frame();
                p.sync_history();
            }
            if host
                .net
                .as_ref()
                .is_some_and(|n| n.hosting && n.host_peer_count() == Some(2))
                && guest.is_delegated_collab_client()
                && !guest.doc.collab.in_snapshot
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "host+guest failed to join shared room"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        (path, host, guest)
    }

    fn pump_pair_until(
        host: &mut SheetApp,
        guest: &mut SheetApp,
        what: &str,
        mut done: impl FnMut(&mut SheetApp, &mut SheetApp) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            for p in [&mut *host, &mut *guest] {
                p.poll_net();
                p.drain_collab_outbox_frame();
                p.sync_history();
                p.poll_save();
            }
            if done(host, guest) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn guest_remote_style_axis_merge_filter_note_visibility_and_styled_sort_clear_dirty_on_host_save() {
        use sheetcore::sync::{SheetMetaKind, SheetTabSync};

        let env = crate::test_env::TestEnv::new("guest-remote-sync-clear-dirty");
        let ctx = egui::Context::default();
        let (_path, mut host, mut guest) =
            open_shared_pair_for_sync_tests(&env, &ctx, "room/remote_sync.xlsx", true);

        // 1. Host cell style (Styles / StylePalette).
        host.sel = (1, 0);
        host.sel_end = (2, 1);
        assert!(host.apply_style_xy(|st, _, _| {
            st.bold = true;
            st.fill = Some([255, 240, 200]);
        }));

        // 2. Host full-column & full-row axis styles (AxisStyles).
        host.sel = (0, 2);
        host.sel_end = (sheetcore::sync::MAX_ROWS - 1, 2);
        assert!(host.apply_style_xy(|st, _, _| st.italic = true));
        host.sel = (5, 0);
        host.sel_end = (5, sheetcore::sync::MAX_COLS - 1);
        assert!(host.apply_style_xy(|st, _, _| st.underline = true));

        // 3. Host merge (Merge).
        host.sel = (6, 0);
        host.sel_end = (6, 2);
        host.toggle_merge(true);

        // 4. Host format painter (Styles + Merge).
        let bold_fill_sid = host.wb.sheet(0).style_of(1, 0);
        host.clipboard.format_painter = Some(crate::FormatPainter {
            rect: (1, 0, 1, 0),
            styles: vec![vec![bold_fill_sid]],
            merges: Vec::new(),
            cf_blocks: Vec::new(),
            cf_dxfs: Vec::new(),
            continuous: false,
            wb_epoch: host.workspace.wb_epoch,
            sheet: 0,
        });
        host.sel = (7, 0);
        host.sel_end = (7, 0);
        host.apply_format_painter();

        // 5. Host remote SheetMeta: Note, Hyperlink, AutoFilter, SheetTab(Visibility).
        assert!(host.send_ordered_sheet_meta(
            0,
            SheetMetaKind::Note {
                row: 1,
                col: 1,
                text: Some("reviewed".into()),
                author: "host".into(),
            },
        ));
        assert!(host.send_ordered_sheet_meta(
            0,
            SheetMetaKind::Hyperlink {
                row: 2,
                col: 1,
                target: Some("https://example.com".into()),
                tooltip: "docs".into(),
            },
        ));
        assert!(host.send_ordered_sheet_meta(
            0,
            SheetMetaKind::AutoFilter {
                range: Some((0, 0, 4, 1)),
            },
        ));
        assert!(host.send_ordered_sheet_meta(
            0,
            SheetMetaKind::SheetTab(SheetTabSync::Visibility {
                name: "Sheet2".into(),
                hidden: true,
                very_hidden: false,
            }),
        ));

        pump_pair_until(&mut host, &mut guest, "remote style/meta convergence", |_, g| {
            let s0 = g.wb.sheet(0);
            g.wb.styles.get(s0.style_of(1, 0)).bold
                && g.wb.styles.get(s0.style_of(7, 0)).bold
                && s0.col_styles.contains_key(&2)
                && s0.row_styles.contains_key(&5)
                && s0.merges.contains(&(6, 0, 6, 2))
                && s0.notes.contains_key(&sheetcore::CellRef::new(1, 1))
                && s0.hyperlinks.contains_key(&(2, 1))
                && s0.filter.as_ref().is_some_and(|f| f.range == (0, 0, 4, 1))
                && g.wb.sheet(1).is_hidden()
        });

        // 6. Styled remote sort via `apply_remote_sort` (non-empty `batch.styles`!).
        let styled_sort_style = sheetcore::style::CellStyle {
            bold: true,
            italic: true,
            ..Default::default()
        };
        let sort_ts = host
            .doc
            .collab
            .peer
            .as_mut()
            .map(|p| {
                p.clock = p.clock.saturating_add(1);
                p.clock
            })
            .unwrap_or(100);
        let sort_op = std::sync::Arc::new(sheetcore::sync::Op {
            site: host.net.as_ref().unwrap().site,
            ts: sort_ts,
            sheet: 0,
            row: 1,
            col: 0,
            value: sheetcore::sync::ValueWire::Number(1.0),
            formula: None,
        });
        let sort_plan = sheetcore::sync::SortPermutation {
            structural_revision: 0,
            sheet: 0,
            name: host.wb.sheet(0).name.clone(),
            region: (1, 0, 1, 0),
            horizontal: false,
            order: vec![0],
            first_ts: sort_ts,
            site: host.net.as_ref().unwrap().site,
            digest: [0; 32],
        };
        let sort_batch = crate::net_sort::SortBatch::new(
            sort_plan,
            vec![sort_op],
            vec![(1, 0, styled_sort_style)],
        );
        guest.apply_remote_sort(&sort_batch);

        assert!(guest.wb.dirty, "guest should be dirty before host autosaves");
        assert!(
            guest.host_receipt_covers_workbook(),
            "guest receiving remote styles/axis-styles/merges/notes/hyperlinks/autofilter/visibility/styled-sort must remain covered by host receipt"
        );

        // Live synced guest must write 0 AutoRecover drafts even when recovery interval elapsed.
        let stale = Some(std::time::Instant::now() - std::time::Duration::from_secs(30));
        guest.tasks.last_edit = stale;
        guest.tasks.autosave_dirty_since = stale;
        guest.app.recovery_last_tick =
            std::time::Instant::now() - std::time::Duration::from_secs(30);
        guest.tick_recovery(&ctx);
        assert!(
            guest.app.recovery_inflight_gen.is_empty() && guest.app.recovery_saved_gen.is_empty(),
            "synced guest must write 0 AutoRecover drafts after style/meta edits"
        );

        // Host autosaves -> Guest receives Msg::Saved -> Guest clears `wb.dirty == false` and all dirty meta flags!
        assert!(host.net.as_ref().unwrap().set_room_autosave(true));
        host.tasks.last_edit = stale;
        host.tasks.autosave_dirty_since = stale;
        pump_pair_until(&mut host, &mut guest, "host autosave clears guest dirty", |h, g| {
            h.tick_autosave(None);
            !h.wb.dirty && h.tasks.saving.is_none() && !g.wb.dirty
        });
        assert!(!guest.wb.dirty);
        assert!(guest.host_receipt_covers_workbook());
        let g0 = guest.wb.sheet(0);
        assert!(!g0.row_styles_dirty && !g0.col_styles_dirty);
        assert!(!g0.notes_dirty && !g0.hyperlinks_dirty);
        assert!(!g0.filter_dirty && !g0.layout_dirty);
        assert!(!guest.wb.sheet(1).hidden_dirty);

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn m5p3d2_734_real_multi_row_styled_sort_syncs_values_and_styles_across_host_guest_and_reopen() {
        let env = crate::test_env::TestEnv::new("m5p3d2-734-real-styled-sort");
        let ctx = egui::Context::default();
        let (path, mut host, mut guest) =
            open_shared_pair_for_sync_tests(&env, &ctx, "room/styled_sort_real.xlsx", false);

        // Distinct row styles on A2:B5 (rows 1..=4), initially ordered [4, 3, 2, 1]:
        //   row 1 (4.0, "row-1"): bold,            fill=[255, 220, 220]
        //   row 2 (3.0, "row-2"): italic,          fill=[220, 255, 220]
        //   row 3 (2.0, "row-3"): underline,       fill=[220, 220, 255]
        //   row 4 (1.0, "row-4"): bold + italic,   fill=[255, 245, 200]
        let row_specs: [(u32, bool, bool, bool, [u8; 3]); 4] = [
            (1, true, false, false, [255, 220, 220]),
            (2, false, true, false, [220, 255, 220]),
            (3, false, false, true, [220, 220, 255]),
            (4, true, true, false, [255, 245, 200]),
        ];
        for (r, bold, italic, underline, rgb) in row_specs {
            host.sel = (r, 0);
            host.sel_end = (r, 1);
            assert!(host.apply_style_xy(|st, _, _| {
                st.bold = bold;
                st.italic = italic;
                st.underline = underline;
                st.fill = Some(rgb);
            }));
        }
        pump_pair_until(&mut host, &mut guest, "pre-sort row styles converge on guest", |_, g| {
            let s0 = g.wb.sheet(0);
            let st1 = g.wb.styles.get(s0.style_of(1, 0));
            let st2 = g.wb.styles.get(s0.style_of(2, 0));
            let st3 = g.wb.styles.get(s0.style_of(3, 0));
            let st4 = g.wb.styles.get(s0.style_of(4, 1));
            st1.bold
                && !st1.italic
                && st1.fill == Some([255, 220, 220])
                && st2.italic
                && st2.fill == Some([220, 255, 220])
                && st3.underline
                && st3.fill == Some([220, 220, 255])
                && st4.bold
                && st4.italic
                && st4.fill == Some([255, 245, 200])
        });

        // Run the REAL production multi-row sort path on host (ascending by column A over A2:B5).
        host.sort_region_data_only((1, 0, 4, 1), 0, true);
        pump_pair_until(
            &mut host,
            &mut guest,
            "real multi-row styled sort converges on host and guest",
            |h, g| {
                h.net.as_ref().is_some_and(|n| n.pending_sort_ranges().is_empty())
                    && h.wb.sheet(0).value(1, 0) == Value::Number(1.0)
                    && g.wb.sheet(0).value(1, 0) == Value::Number(1.0)
                    && g.wb.sheet(0).value(4, 0) == Value::Number(4.0)
                    && g.wb.styles.get(g.wb.sheet(0).style_of(1, 0)).italic
                    && g.wb.styles.get(g.wb.sheet(0).style_of(4, 0)).fill == Some([255, 220, 220])
            },
        );
        assert!(
            guest.host_receipt_covers_workbook(),
            "guest receiving real styled sort must remain covered for delegated save"
        );

        // Save via real delegated save from guest -> host writes disk & clears dirty on both peers.
        assert!(guest.wb.dirty, "guest should be dirty after remote styled sort before save");
        guest.save(false);
        assert!(
            guest.doc.collab.delegated_save_pending.is_some(),
            "delegated save should be initiated on guest, status={}",
            guest.status
        );
        pump_pair_until(
            &mut host,
            &mut guest,
            "delegated save writes sorted styled workbook to disk and clears dirty",
            |h, g| {
                !h.wb.dirty
                    && h.tasks.saving.is_none()
                    && !g.wb.dirty
                    && g.doc.collab.delegated_save_pending.is_none()
            },
        );

        let reopened = sheetcore::xlsx::load(&path).expect("reopen saved styled-sort workbook");
        let expected_rows: [(u32, f64, &str, bool, bool, bool, [u8; 3]); 4] = [
            (1, 1.0, "row-4", true, true, false, [255, 245, 200]),
            (2, 2.0, "row-3", false, false, true, [220, 220, 255]),
            (3, 3.0, "row-2", false, true, false, [220, 255, 220]),
            (4, 4.0, "row-1", true, false, false, [255, 220, 220]),
        ];
        for (label, wb) in [("host", &host.wb), ("guest", &guest.wb), ("reopened", &reopened)] {
            let sh = wb.sheet(0);
            assert_eq!(sh.value(0, 0), Value::Text("Header".into()), "{label}: header A1");
            for &(r, num, txt, bold, italic, underline, rgb) in &expected_rows {
                assert_eq!(sh.value(r, 0), Value::Number(num), "{label}: row {r} col 0 value");
                assert_eq!(sh.value(r, 1), Value::Text(txt.into()), "{label}: row {r} col 1 value");
                for c in 0..=1u32 {
                    let st = wb.styles.get(sh.style_of(r, c));
                    assert_eq!(
                        (st.bold, st.italic, st.underline, st.fill),
                        (bold, italic, underline, Some(rgb)),
                        "{label}: row {r} col {c} style mismatch after styled sort"
                    );
                }
            }
        }

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn guest_local_delegated_style_axis_merge_painter_and_mixed_batch_clear_dirty_after_host_save_while_local_only_stays_dirty() {
        use sheetcore::tx::{CellBatchIntent, CellWrite};

        let env = crate::test_env::TestEnv::new("guest-local-delegated-sync");
        let ctx = egui::Context::default();
        let (_path, mut host, mut guest) =
            open_shared_pair_for_sync_tests(&env, &ctx, "room/local_delegated.xlsx", false);

        // 1. Guest local cell style (`apply_style_xy`).
        guest.sel = (1, 0);
        guest.sel_end = (1, 1);
        assert!(guest.apply_style_xy(|st, _, _| {
            st.bold = true;
            st.fill = Some([220, 235, 255]);
        }));
        assert!(guest.host_receipt_covers_workbook());

        // 2. Guest local axis style (`apply_style_xy` full column).
        guest.sel = (0, 3);
        guest.sel_end = (sheetcore::sync::MAX_ROWS - 1, 3);
        assert!(guest.apply_style_xy(|st, _, _| st.italic = true));
        assert!(guest.host_receipt_covers_workbook());

        // 3. Guest local merge (empty range -> no confirmation prompt) + unmerge_and_fill.
        guest.sel = (8, 0);
        guest.sel_end = (8, 1);
        guest.toggle_merge(true);
        assert!(guest.wb.sheet(0).merges.contains(&(8, 0, 8, 1)));
        assert!(guest.host_receipt_covers_workbook());
        guest.unmerge_and_fill();
        assert!(!guest.wb.sheet(0).merges.contains(&(8, 0, 8, 1)));
        assert!(guest.host_receipt_covers_workbook());

        // 4. Guest local format painter.
        let painted_sid = guest.wb.sheet(0).style_of(1, 0);
        guest.clipboard.format_painter = Some(crate::FormatPainter {
            rect: (1, 0, 1, 0),
            styles: vec![vec![painted_sid]],
            merges: Vec::new(),
            cf_blocks: Vec::new(),
            cf_dxfs: Vec::new(),
            continuous: false,
            wb_epoch: guest.workspace.wb_epoch,
            sheet: 0,
        });
        guest.sel = (9, 0);
        guest.sel_end = (9, 0);
        guest.apply_format_painter();
        assert!(guest.host_receipt_covers_workbook());

        // 5. Guest pure style CellBatch (`format_numbers` path) and mixed cell+style CellBatch.
        let fmt_sid = guest.wb.styles.intern(sheetcore::style::CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        guest
            .execute_cell_batch_edit(
                CellBatchIntent::new(0, vec![CellWrite::style(2, 0, fmt_sid)]),
                "数字格式",
                (0, 2, 0),
            )
            .unwrap();
        assert!(guest.host_receipt_covers_workbook());
        guest
            .execute_cell_batch_edit(
                CellBatchIntent::new(
                    0,
                    vec![CellWrite::cell_and_style(
                        3,
                        0,
                        sheetcore::model::Cell {
                            value: Value::Number(987.65),
                            formula: None,
                        },
                        fmt_sid,
                    )],
                ),
                "数值+格式",
                (0, 3, 0),
            )
            .unwrap();
        assert!(guest.host_receipt_covers_workbook());

        // M10 check: a stale older Host receipt (acked=0, wm=Some(0)) MUST NOT clear guest dirty!
        doc_io::save::receive_host_save_with_receipts(
            &mut *guest,
            0,
            u64::MAX,
            Some(0),
            None,
            None,
        );
        assert!(
            guest.wb.dirty,
            "stale host save receipt must never clear unconfirmed local guest style/cell edits"
        );

        // Wait for Host to receive all Guest edits, then autosave on Host -> Guest clears dirty!
        pump_pair_until(&mut host, &mut guest, "host receives guest edits", |h, _| {
            let s0 = h.wb.sheet(0);
            h.wb.styles.get(s0.style_of(1, 0)).bold
                && s0.col_styles.contains_key(&3)
                && h.wb.styles.get(s0.style_of(9, 0)).bold
                && s0.value(3, 0) == Value::Number(987.65)
                && h.wb.styles.get(s0.style_of(3, 0)).format == "#,##0.00"
        });
        let stale = Some(std::time::Instant::now() - std::time::Duration::from_secs(30));
        assert!(host.net.as_ref().unwrap().set_room_autosave(true));
        host.tasks.last_edit = stale;
        host.tasks.autosave_dirty_since = stale;
        pump_pair_until(&mut host, &mut guest, "host autosave clears guest edits", |h, g| {
            h.tick_autosave(None);
            !h.wb.dirty && h.tasks.saving.is_none() && !g.wb.dirty
        });
        assert!(!guest.wb.dirty);
        assert!(guest.host_receipt_covers_workbook());
        assert!(!guest.wb.sheet(0).col_styles_dirty);

        // Guest AutoRecover writes 0 drafts on clean/synced state.
        guest.app.recovery_last_tick =
            std::time::Instant::now() - std::time::Duration::from_secs(30);
        guest.tick_recovery(&ctx);
        assert!(
            guest.app.recovery_inflight_gen.is_empty() && guest.app.recovery_saved_gen.is_empty()
        );

        // M10 negative guard: an unconfirmed local-only edit MUST remain dirty=true even after
        // subsequent remote style/merge broadcasts and Host Msg::Saved!
        guest
            .execute_cell_batch_tx(
                CellBatchIntent::new(
                    0,
                    vec![CellWrite::cell(
                        12,
                        0,
                        sheetcore::model::Cell {
                            value: Value::Number(555.0),
                            formula: None,
                        },
                    )],
                ),
                None,
                (0, 12, 0),
            )
            .unwrap();
        assert!(guest.wb.dirty && !guest.host_receipt_covers_workbook());

        host.sel = (1, 1);
        host.sel_end = (1, 1);
        assert!(host.apply_style_xy(|st, _, _| st.underline = true));
        pump_pair_until(&mut host, &mut guest, "remote style after local-only edit", |_, g| {
            g.wb.styles.get(g.wb.sheet(0).style_of(1, 1)).underline
        });
        host.tasks.last_edit = stale;
        host.tasks.autosave_dirty_since = stale;
        pump_pair_until(&mut host, &mut guest, "host save after local-only edit", |h, _| {
            h.tick_autosave(None);
            !h.wb.dirty && h.tasks.saving.is_none()
        });
        doc_io::save::receive_host_save_with_receipts(
            &mut *guest,
            u64::MAX,
            u64::MAX,
            Some(u64::MAX),
            None,
            None,
        );
        assert!(
            guest.wb.dirty && !guest.host_receipt_covers_workbook(),
            "unconfirmed local-only edit must stay dirty=true even after subsequent remote style & Host Saved"
        );
        assert_eq!(guest.wb.sheet(0).value(12, 0), Value::Number(555.0));

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn prepared_snapshot_done_offloads_post_seed_ops_and_prior_drop_with_exact_m10_parity() {
        use sheetcore::tx::{CellBatchIntent, CellWrite};
        use std::sync::atomic::Ordering;

        let env = crate::test_env::TestEnv::new("prepared-snap-offload-m10");
        let ctx = egui::Context::default();
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let path = env.path("room/prepared_offload.xlsx");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // Build a 2-sheet workbook ("总表", "明细") with 2,500 initial rows + a 110k-row axis style span
        // so both prior-workbook offload AND span-level axis style checks are exercised.
        let mut initial = Workbook::new_blank();
        initial.sheets[0].name = "总表".into();
        initial.sheets.push(sheetcore::Sheet::new("明细"));
        let bold_sid = initial.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        initial.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: Value::Text("序号".into()),
                formula: None,
            },
        );
        initial.sheets[0].set(
            0,
            1,
            sheetcore::model::Cell {
                value: Value::Text("标签".into()),
                formula: None,
            },
        );
        for r in 1..=2_500u32 {
            initial.sheets[0].set(
                r,
                0,
                sheetcore::model::Cell {
                    value: Value::Number(f64::from(2_501 - r)),
                    formula: None,
                },
            );
            initial.sheets[0].set(
                r,
                1,
                sheetcore::model::Cell {
                    value: Value::Text(format!("seed-{r:04}").into()),
                    formula: None,
                },
            );
            if r % 5 == 0 {
                initial.sheets[0].set_style(r, 0, bold_sid);
            }
        }
        initial.sheets[1].set(
            0,
            0,
            sheetcore::model::Cell {
                value: Value::Empty,
                formula: Some("'总表'!A2*10".into()),
            },
        );
        initial.sheets[0].set_row_styles_ranges([(10_000, 120_000, bold_sid)]);
        sheetcore::formula::recalc_all(&mut initial);
        sheetcore::xlsx::save_atomic(&path, &initial).unwrap();
        session_lock::set_dir_marked_shared(&path, true).unwrap();

        let open_peer = |name: &str| {
            let mut p = SheetApp::new_with_context(&ctx, None);
            p.app.my_name = name.into();
            p.workspace.has_open_workbook = true;
            p.workspace.show_start = false;
            p.app.autosave = false;
            p.app.prefs.autosave = false;
            p.wb = sheetcore::xlsx::load(&path).unwrap();
            p.doc.calc.deps = sheetcore::formula::deps::Deps::build(&p.wb).into();
            p.doc.calc.deps_built = true;
            p.try_auto_join();
            p
        };

        // 1) Host opens and starts hosting.
        let mut host = open_peer("host");
        assert!(host.net.as_ref().is_some_and(|n| n.hosting));

        // 2) Host executes a post-seed 2,500-row bulk edit + sort BEFORE Guest joins,
        //    so the full snapshot delivered to Guest carries 5,000+ post-seed `ts > 1` overlay ops!
        let mut writes = Vec::with_capacity(2_500);
        for r in 1..=2_500u32 {
            writes.push(CellWrite::cell(
                r,
                0,
                sheetcore::model::Cell {
                    value: Value::Number(f64::from(2_501 - r) * 2.0),
                    formula: None,
                },
            ));
        }
        host.execute_cell_batch_edit(
            CellBatchIntent::new(0, writes),
            "post-seed batch",
            (0, 1, 0),
        )
        .unwrap();
        let recalc_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        if host.wb.calc_pending && !host.tasks.recalc_pending() {
            host.request_silent_bg_recalc();
        }
        while host.tasks.recalc_pending() || host.wb.calc_pending {
            host.start_silent_recalc(&ctx);
            host.poll_silent_recalc();
            if host.wb.calc_pending && !host.tasks.recalc_pending() {
                host.request_silent_bg_recalc();
            }
            assert!(std::time::Instant::now() < recalc_deadline, "host recalc timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        host.drain_collab_outbox_frame();
        host.sort_region_data_only((1, 0, 2_500, 1), 0, true);
        let sort_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.tasks.reorder.is_some() || host.wb.sheet(0).value(1, 0) != Value::Number(2.0) {
            host.poll_reorder();
            host.poll_net();
            host.drain_collab_outbox_frame();
            assert!(
                std::time::Instant::now() < sort_deadline,
                "host sort timed out (status={}, A2={:?})",
                host.status,
                host.wb.sheet(0).value(1, 0)
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(2.0));
        assert_eq!(host.wb.sheet(0).value(2_500, 0), Value::Number(5_000.0));
        host.drain_collab_outbox_frame();

        // 3) Guest joins the room while holding its 2,500-row prior workbook from disk.
        let fast_before = net::PREPARED_PEER_FAST_INSTALLS.load(Ordering::Relaxed);
        let offload_before = net::SNAPSHOT_PRIOR_OFFLOADS.load(Ordering::Relaxed);
        let mut guest = open_peer("guest");
        pump_pair_until(&mut host, &mut guest, "guest completes PreparedSnapshotDone", |h, g| {
            h.net.as_ref().is_some_and(|n| n.host_peer_count() == Some(2))
                && g.is_delegated_collab_client()
                && g.doc.collab.joined_doc
                && !g.doc.collab.in_snapshot
        });

        assert!(
            net::PREPARED_PEER_FAST_INSTALLS.load(Ordering::Relaxed) > fast_before,
            "PreparedGuestSnapshot must install pre-built BaselineBook + post-seed overlay ops in O(1) on UI thread"
        );
        assert!(
            net::SNAPSHOT_PRIOR_OFFLOADS.load(Ordering::Relaxed) > offload_before,
            "PreparedGuestSnapshot must offload prior workbook/peer disposal off UI thread"
        );

        // 4) Exact M10 parity between Host and Guest across sorted rows, styles, names, and Peer::cells!
        assert_eq!(guest.wb.sheets.len(), 2);
        assert_eq!(guest.wb.sheets[0].name, "总表");
        assert_eq!(guest.wb.sheets[1].name, "明细");
        for r in [1u32, 2, 125, 1_250, 2_499, 2_500] {
            assert_eq!(
                guest.wb.sheet(0).value(r, 0),
                host.wb.sheet(0).value(r, 0),
                "row {r} col 0 mismatch"
            );
            assert_eq!(
                guest.wb.sheet(0).value(r, 1),
                host.wb.sheet(0).value(r, 1),
                "row {r} col 1 mismatch"
            );
            assert_eq!(
                guest.wb.styles.get(guest.wb.sheet(0).style_of(r, 0)).bold,
                host.wb.styles.get(host.wb.sheet(0).style_of(r, 0)).bold,
                "row {r} style mismatch"
            );
            let h_op = host.doc.collab.peer.as_ref().unwrap().cells.get(&(0, r, 0)).unwrap();
            let g_op = guest.doc.collab.peer.as_ref().unwrap().cells.get(&(0, r, 0)).unwrap();
            assert_eq!((g_op.ts, g_op.site), (h_op.ts, h_op.site), "Peer::cells LWW stamp mismatch at row {r}");
        }
        assert_eq!(
            guest.wb.sheet(1).formula_of(0, 0),
            host.wb.sheet(1).formula_of(0, 0)
        );
        assert!(guest.wb.styles.get(guest.wb.sheet(0).style_of(50_000, 0)).bold);

        // 5) Subsequent live edit immediately after PreparedSnapshotDone preserves strict FIFO ordering.
        host.execute_cell_batch_edit(
            CellBatchIntent::new(
                0,
                vec![CellWrite::cell(
                    1,
                    2,
                    sheetcore::model::Cell {
                        value: Value::Text("live-after-prepared".into()),
                        formula: None,
                    },
                )],
            ),
            "live-after-prepared",
            (0, 1, 2),
        )
        .unwrap();
        pump_pair_until(&mut host, &mut guest, "live op after PreparedSnapshotDone", |_, g| {
            g.wb.sheet(0).value(1, 2) == Value::Text("live-after-prepared".into())
        });

        guest.leave_session();
        host.leave_session();
    }
}

#[cfg(test)]
mod ocr_media_collab_tests {
    use super::*;
    use crate::net::NetEvent;
    use sheetcore::model::{Cell, Value, Workbook};
    use sheetcore::pic::{MediaDigest, Picture};
    use sheetcore::tx::CanvasObjectsPatch;
    use std::time::{Duration, Instant};

    fn make_png(seed: u8, len: usize) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        out.resize(len.max(64), seed);
        out
    }

    fn poll_pair_until(
        host: &mut SheetApp,
        guest: &mut SheetApp,
        timeout_secs: u64,
        desc: &str,
        mut cond: impl FnMut(&SheetApp, &SheetApp) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            host.poll_net();
            guest.poll_net();
            host.poll_save();
            guest.poll_save();
            if cond(host, guest) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {desc}; host_status={:?}, guest_status={:?}",
                host.status,
                guest.status
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Leaving because of a protocol mismatch still leaves the picture unfetched.
    #[test]
    fn m314x_a_protocol_mismatch_keeps_an_unfetched_cell_picture_from_being_saved_away() {
        let env = crate::test_env::TestEnv::new("m314x-mismatch-missing-dispimg");
        let ctx = egui::Context::default();
        for left_first in [false, true] {
            let path = env.path(&format!("mismatch-{left_first}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
            let before = std::fs::read(&path).unwrap();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.wb = sheetcore::xlsx::load(&path).unwrap();
            app.wb.sheet_mut(0).set(0, 0, Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("ID_LATE",1)"#.into()),
            });
            app.wb.dirty = true;
            app.doc.collab.media.reset_from_manifest(
                42,
                true,
                Vec::new(),
                vec![crate::collab_media::PendingCellImageMeta {
                    id: "ID_LATE".into(),
                    ext: "png".into(),
                    alt: String::new(),
                    width: 16,
                    height: 16,
                    sha256: [0x5A; 32],
                    byte_len: 128,
                    needs_fetch: true,
                }],
                false,
            );
            if left_first {
                app.leave_session();
            }
            app.handle_protocol_mismatch_rejection("版本较旧".into());
            assert!(app.net.is_none());
            assert!(app.doc.collab.media.has_unhydrated_remote_dispimg(&app.wb), "{left_first}");
            app.save(false);
            assert!(app.tasks.saving.is_none() && app.status.contains("远端图片"), "{}", app.status);
            assert!(app.wb.dirty);
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    /// Undo can bring back a cell picture whose download ended while the cell was overwritten.
    #[test]
    fn m314x_a_cell_picture_restored_by_undo_is_still_known_to_be_missing() {
        let env = crate::test_env::TestEnv::new("m314x-undo-missing-dispimg");
        let ctx = egui::Context::default();
        for (mode, retryable) in [("failed", Some(false)), ("retry", Some(true)), ("untouched", None)] {
            for live in [false, true] {
                let name = format!("{mode} live={live}");
                let path = env.path(&format!("{mode}-{live}.xlsx"));
                sheetcore::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
                let mut app = SheetApp::new_with_context(&ctx, None);
                app.workspace.show_start = false;
                app.workspace.has_open_workbook = true;
                app.wb = sheetcore::xlsx::load(&path).unwrap();
                app.wb.sheet_mut(0).set(0, 0, Cell {
                    value: Value::Empty,
                    formula: Some(r#"=DISPIMG("ID_LATE",1)"#.into()),
                });
                let sha = [0x5A; 32];
                app.doc.collab.media.reset_from_manifest(
                    42,
                    true,
                    Vec::new(),
                    vec![crate::collab_media::PendingCellImageMeta {
                        id: "ID_LATE".into(),
                        ext: "png".into(),
                        alt: String::new(),
                        width: 16,
                        height: 16,
                        sha256: sha,
                        byte_len: 128,
                        needs_fetch: true,
                    }],
                    false,
                );
                let req = app.doc.collab.media.next_requests_to_dispatch(Instant::now(), 1)[0].req_id;
                if !live {
                    app.sel = (0, 0);
                    app.sel_end = (0, 0);
                    app.begin_edit(Some("37".into()));
                    assert!(app.commit_edit(None), "{name}");
                }
                if let Some(retryable) = retryable {
                    app.handle_guest_media_failed(42, req, sha, retryable, "迟到的失败".into(), None);
                }
                if !live {
                    // Nothing shows the picture now, so it must not hold up a save.
                    assert!(!app.doc.collab.media.has_unhydrated_remote_dispimg(&app.wb), "{name}");
                    app.do_undo(false);
                }
                assert!(app.wb.sheet(0).get(0, 0).unwrap().formula.is_some(), "{name}");
                assert!(app.doc.collab.media.has_unhydrated_remote_dispimg(&app.wb), "{name}");
                app.wb.dirty = true;
                app.save(false);
                assert!(app.tasks.saving.is_none() && app.status.contains("远端图片"), "{name}: {}", app.status);
            }
        }
    }

    #[test]
    fn c8_departed_guest_can_save_a_copy_without_the_missing_pictures() {
        let env = crate::test_env::TestEnv::new("c8-departed-guest-copy");
        let ctx = egui::Context::default();
        let path = env.path("base.xlsx");
        sheetcore::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        app.wb.sheet_mut(0).pictures.push(Picture {
            rect: (0, 0, 2, 2),
            part: "xl/media/never_arrived.png".into(),
            ext: "png".into(),
            name: "Missing".into(),
            ..Picture::default()
        });
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell { value: Value::Empty, formula: Some(r#"=DISPIMG("ID_NEVER_ARRIVED",1)"#.into()) },
        );
        app.doc.collab.media.reset_from_manifest(
            42,
            true,
            Vec::new(),
            vec![crate::collab_media::PendingCellImageMeta {
                id: "ID_NEVER_ARRIVED".into(),
                ext: "png".into(),
                alt: String::new(),
                width: 16,
                height: 16,
                sha256: [0x5A; 32],
                byte_len: 128,
                needs_fetch: true,
            }],
            false,
        );

        app.save(false);
        assert!(app.tasks.saving.is_none() && app.status.contains("远端图片"), "{}", app.status);
        let notice = app.doc.load.notice.as_ref().expect("a refused save must offer a way out");
        assert_eq!(notice.tag, Some("collab_missing_pictures"));
        assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::SaveWithoutMissingPictures));

        let out = env.path("copy.xlsx");
        env.sc("SC_SAVE_AS", out.to_str().unwrap());
        crate::doc_io::save::save_copy_without_missing_pictures(&mut *app);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        assert!(app.doc.collab.media.has_unhydrated_remote_dispimg(&app.wb));
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.saving.is_some() {
            app.poll_save();
            assert!(Instant::now() < deadline, "save timed out: {}", app.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(out.exists(), "{}", app.status);
        assert!(app.doc.load.notice.as_ref().is_none_or(|n| n.tag != Some("collab_missing_pictures")));
        assert!(app.wb.sheet(0).pictures.is_empty());
        assert!(!app.doc.collab.media.has_unhydrated_remote_dispimg(&app.wb));
        assert!(sheetcore::xlsx::load(&out).unwrap().sheet(0).pictures.is_empty());
    }

    #[test]
    fn c8_shared_disk_guest_save_guards_and_failover_catch_unhydrated_picture_and_dispimg() {
        let env = crate::test_env::TestEnv::new("c8-shared-disk-guards");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();

        // Save a clean disk workbook so `wb.path.is_some()` (shared-disk Guest!).
        let disk_path = env.path("shared_base.xlsx");
        let base_wb = Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&disk_path, &base_wb).unwrap();

        // (A) Offline user typing `=DISPIMG("placeholder", 1)` AND offline Excel file with lost
        //     `xl/NULL` picture target MUST still be able to save cleanly!
        let mut offline_app = SheetApp::new_with_context(&ctx, None);
        offline_app.workspace.show_start = false;
        offline_app.workspace.has_open_workbook = true;
        offline_app.wb = sheetcore::xlsx::load(&disk_path).unwrap();
        offline_app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("placeholder",1)"#.into()),
            },
        );
        offline_app.wb.sheet_mut(0).pictures.push(Picture {
            rect: (0, 0, 1, 1),
            part: "xl/NULL".into(),
            data: None,
            ext: "png".into(),
            name: "LostPlaceholder".into(),
            ..Picture::default()
        });
        assert!(
            crate::doc_io::save::unhydrated_remote_picture_parts(&offline_app.wb).is_empty(),
            "offline xl/NULL lost-picture target must not be treated as an unhydrated remote picture"
        );
        let offline_out = env.path("offline_placeholder_ok.xlsx");
        let offline_target = sheetcore::xlsx::SaveTarget::new_file(&offline_out).unwrap();
        crate::doc_io::save::resume_deferred_media_save(&mut *offline_app, true, Some(offline_target));
        let dl = Instant::now() + Duration::from_secs(10);
        while offline_app.tasks.saving.is_some() {
            offline_app.poll_save();
            assert!(Instant::now() < dl, "offline save timed out: {}", offline_app.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            offline_out.exists(),
            "offline workbook with placeholder DISPIMG and xl/NULL must save cleanly: {}",
            offline_app.status
        );
        // Ctrl+S in-place save (`save_committed`) must also succeed for the offline workbook!
        offline_app.save(false);
        let dl_inplace = Instant::now() + Duration::from_secs(10);
        while offline_app.tasks.saving.is_some() {
            offline_app.poll_save();
            assert!(Instant::now() < dl_inplace, "offline in-place save timed out: {}", offline_app.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !offline_app.status.contains("远端图片"),
            "offline in-place save must not be blocked by remote media guard: {}",
            offline_app.status
        );

        // (B) Shared-disk Guest (`wb.path.is_some()`) with an unhydrated remote floating picture
        //     (part NOT in disk_path ZIP) AND a Gen 9 unhydrated remote DISPIMG asset:
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(&disk_path).unwrap();
        assert!(app.wb.path.is_some());

        app.wb.sheet_mut(0).pictures.push(Picture {
            rect: (0, 0, 2, 2),
            part: "xl/media/remote_only_unhydrated.png".into(),
            data: None,
            ext: "png".into(),
            name: "RemoteUnhydrated".into(),
            ..Picture::default()
        });
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("ID_REMOTE_MISSING",1)"#.into()),
            },
        );
        app.doc.collab.media.reset_from_manifest(
            42,
            true,
            Vec::new(),
            vec![crate::collab_media::PendingCellImageMeta {
                id: "ID_REMOTE_MISSING".into(),
                ext: "png".into(),
                alt: "remote".into(),
                width: 16,
                height: 16,
                sha256: [0x5A; 32],
                byte_len: 128,
                needs_fetch: true,
            }],
            false,
        );

        // 1) start_document_save_to must block unhydrated remote picture even when wb.path.is_some()!
        let out_copy = env.path("must_not_save_c8.xlsx");
        let target = sheetcore::xlsx::SaveTarget::new_file(&out_copy).unwrap();
        app.tasks.pictures.state(&app.wb);
        app.tasks.pictures.settle();
        let err = crate::doc_io::save::start_document_save_to(
            &mut app.wb,
            &mut app.tasks,
            None,
            true,
            &[],
            None,
            app.doc_gen,
            None,
            Some(target),
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("远端图片") || err.contains("图片"),
            "unexpected save guard error: {err}"
        );
        assert!(!out_copy.exists());

        // 2) Even after removing the floating picture AND calling `leave_session` mid-sync,
        //    the departed Shared-Disk Guest's unhydrated remote DISPIMG STILL blocks Save / Save-As!
        app.wb.sheet_mut(0).pictures.clear();
        assert!(crate::doc_io::save::unhydrated_remote_picture_parts(&app.wb).is_empty());
        app.leave_session();
        assert!(
            app.doc.collab.media.has_unhydrated_remote_dispimg(&app.wb),
            "LeaveRoom must retain unhydrated_remote_dispimg so departed guest cannot save broken"
        );
        // In-place Ctrl+S (`save_committed`) AND Save-As (`resume_deferred_media_save`) both block!
        app.save(false);
        assert!(
            app.tasks.saving.is_none() && app.status.contains("远端图片"),
            "departed guest Ctrl+S must be blocked by unhydrated remote DISPIMG: {}",
            app.status
        );
        let target3 = sheetcore::xlsx::SaveTarget::new_file(&out_copy).unwrap();
        crate::doc_io::save::resume_deferred_media_save(&mut *app, true, Some(target3));
        assert!(app.tasks.saving.is_none() && !out_copy.exists());

        // 3) Failover / promotion (`start_host`) on a shared-disk workbook (`wb.path.is_some()`)
        //    must strip unhydrated remote floating pictures, emit `collab_skipped_pictures` warning
        //    mentioning DISPIMG, AND clear the remote block so the promoted Host CAN save afterward!
        app.wb.sheet_mut(0).pictures.push(Picture {
            rect: (1, 1, 3, 3),
            part: "xl/media/remote_failover_strip.png".into(),
            data: None,
            ext: "png".into(),
            name: "StripMe".into(),
            ..Picture::default()
        });
        app.start_host();
        app.poll_net();
        assert!(
            app.wb.sheet(0).pictures.is_empty(),
            "start_hosting must strip unhydrated remote pictures even when wb.path.is_some()"
        );
        let notice = app
            .doc
            .load
            .notice
            .as_ref()
            .expect("failover must set collab_skipped_pictures notice");
        assert_eq!(notice.tag, Some("collab_skipped_pictures"));
        assert!(
            notice.detail.contains("DISPIMG"),
            "notice must also warn about missing DISPIMG cells: {}",
            notice.detail
        );
        assert!(
            !app.doc.collab.media.has_unhydrated_remote_dispimg(&app.wb),
            "promoted Host must clear unhydrated_remote_dispimg after warning so rescued workbook can save"
        );
        let rescued_out = env.path("promoted_host_rescued_ok.xlsx");
        let rescued_target = sheetcore::xlsx::SaveTarget::new_file(&rescued_out).unwrap();
        crate::doc_io::save::resume_deferred_media_save(&mut *app, true, Some(rescued_target));
        let dl2 = Instant::now() + Duration::from_secs(10);
        while app.tasks.saving.is_some() {
            app.poll_save();
            assert!(Instant::now() < dl2, "promoted host save timed out: {}", app.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            rescued_out.exists(),
            "promoted Host must be able to save after failover warning: {}",
            app.status
        );
        app.leave_session();
    }

    #[test]
    fn h17_unsaved_host_and_guest_undo_deleted_over_8mb_picture_restores_bytes_via_gen9_media() {
        let env = crate::test_env::TestEnv::new("h17-over-8mb-undo-restore");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();

        // Unsaved Host (`wb.path.is_none()`) with a 9 MiB (> 8 MiB inline limit) floating picture!
        let big_bytes = make_png(0x6D, 9 * 1024 * 1024);
        let big_digest = MediaDigest::of_bytes(&big_bytes);
        let mut host_wb = Workbook::new_blank();
        host_wb.sheet_mut(0).pictures.push(Picture {
            rect: (0, 0, 4, 4),
            part: "xl/media/big9mb.png".into(),
            data: Some(Arc::new(big_bytes.clone())),
            ext: "png".into(),
            name: "Big9MB".into(),
            ..Picture::default()
        });
        assert!(host_wb.path.is_none());

        let mut host = SheetApp::new_with_context(&ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.app.my_name = "HostH17".into();
        host.wb = host_wb;
        host.start_host();
        host.poll_net();
        let (addr, secret) = host.active_share_addr_and_secret();
        let invite = crate::session_lock::format_share_invite_message(
            "unsaved_h17.xlsx",
            &addr.unwrap(),
            &secret,
        );

        let mut guest = SheetApp::new_with_context(&ctx, None);
        guest.app.my_name = "GuestH17".into();
        guest.dialogs.collab_chart_app.join_addr = invite;
        guest.join_shared();

        poll_pair_until(
            &mut host,
            &mut guest,
            30,
            "guest joins and hydrates 9 MiB picture",
            |_, g| {
                g.doc.collab.joined_doc
                    && !g.doc.collab.in_snapshot
                    && g.wb
                        .sheet(0)
                        .pictures
                        .first()
                        .and_then(|p| p.data.as_ref())
                        .is_some_and(|d| MediaDigest::of_arc(d) == big_digest)
            },
        );

        // Clear guest media cache (both RAM and disk) BEFORE delete+undo so Guest MUST pull via
        // Gen 9 `collab_media` (proving Host restored bytes AND re-authorized whitelist for Guests!).
        if let Some(net) = guest.net.as_ref() {
            let cache = net.guest_media_cache();
            cache.clear_ram();
            let _ = std::fs::remove_dir_all(cache.disk().root_dir());
        }

        // Host deletes the 9 MiB picture via CanvasObjectsPatch.
        let patch = CanvasObjectsPatch::prepare_pictures(
            &host.wb,
            0,
            &[],
            Vec::new(),
            "删除图片",
        )
        .expect("delete picture patch");
        assert!(
            patch.picture_assets.is_empty(),
            "9 MiB picture exceeds 8 MiB inline budget"
        );
        assert_eq!(patch.deleted_unlined_picture_digests().len(), 1);
        host.submit_canvas_objects_in_room(patch)
            .expect("commit delete picture patch");

        poll_pair_until(
            &mut host,
            &mut guest,
            15,
            "both peers delete 9 MiB picture",
            |h, g| h.wb.sheet(0).pictures.is_empty() && g.wb.sheet(0).pictures.is_empty(),
        );

        // Now Host UNDOES the deletion!
        host.do_undo(false);
        poll_pair_until(
            &mut host,
            &mut guest,
            30,
            "both Host and Guest restore full 9 MiB picture bytes on Undo",
            |h, g| {
                let h_ok = h
                    .wb
                    .sheet(0)
                    .pictures
                    .first()
                    .and_then(|p| p.data.as_ref())
                    .is_some_and(|d| MediaDigest::of_arc(d) == big_digest);
                let g_ok = g
                    .wb
                    .sheet(0)
                    .pictures
                    .first()
                    .and_then(|p| p.data.as_ref())
                    .is_some_and(|d| MediaDigest::of_arc(d) == big_digest);
                h_ok && g_ok
            },
        );

        guest.leave_session();
        host.leave_session();

        // Also verify disk-backed (`pic.data == None`) >8 MiB picture survives Delete -> Host Save (prunes part) -> Undo!
        let disk_path = env.path("disk_h17_9mb.xlsx");
        let mut disk_wb = Workbook::new_blank();
        disk_wb.sheet_mut(0).pictures.push(Picture {
            rect: (0, 0, 4, 4),
            part: "xl/media/disk_big9mb.png".into(),
            data: Some(Arc::new(big_bytes)),
            ext: "png".into(),
            name: "DiskBig9MB".into(),
            ..Picture::default()
        });
        disk_wb.sheet_mut(0).pictures_dirty = true;
        sheetcore::xlsx::save_atomic(&disk_path, &disk_wb).unwrap();
        let loaded_disk_wb = sheetcore::xlsx::load(&disk_path).unwrap();
        assert!(
            loaded_disk_wb.sheet(0).pictures[0].data.is_none(),
            "reloaded disk picture starts lazy (data == None)"
        );

        let mut disk_host = SheetApp::new_with_context(&ctx, None);
        disk_host.workspace.show_start = false;
        disk_host.workspace.has_open_workbook = true;
        disk_host.app.my_name = "DiskHostH17".into();
        disk_host.wb = loaded_disk_wb;
        disk_host.start_host();
        disk_host.poll_net();

        let del_patch = CanvasObjectsPatch::prepare_pictures(
            &disk_host.wb,
            0,
            &[],
            Vec::new(),
            "删除磁盘大图",
        )
        .expect("prepare disk >8 MiB delete patch");
        assert_eq!(del_patch.deleted_unlined_picture_digests().len(), 1);
        disk_host
            .submit_canvas_objects_in_room(del_patch)
            .expect("commit disk >8 MiB delete");
        let dl_del = Instant::now() + Duration::from_secs(10);
        while !disk_host.wb.sheet(0).pictures.is_empty() {
            disk_host.poll_net();
            assert!(Instant::now() < dl_del, "disk delete timed out");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Save on Host so the deleted picture part is pruned from the .xlsx ZIP on disk!
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&disk_path, &disk_host.wb).unwrap();
        receipt.adopt_document(&mut disk_host.wb, &disk_path, true);
        assert!(
            disk_host
                .wb
                .open_media_zip_source()
                .and_then(|mut z| z.read_part("xl/media/disk_big9mb.png", 16 * 1024 * 1024))
                .is_none(),
            "disk ZIP must have pruned the deleted picture part"
        );

        // Undo deletion on Host -> must restore full 9 MiB bytes from Host's undo_retained cache!
        disk_host.do_undo(false);
        let dl_undo = Instant::now() + Duration::from_secs(10);
        while !disk_host
            .wb
            .sheet(0)
            .pictures
            .first()
            .and_then(|p| p.data.as_ref())
            .is_some_and(|d| MediaDigest::of_arc(d) == big_digest)
        {
            disk_host.poll_net();
            assert!(Instant::now() < dl_undo, "disk >8 MiB undo restore timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        disk_host.leave_session();
    }

    #[test]
    fn h19_deleted_picture_prunes_guest_media_and_late_unauthorized_never_locks_save_as() {
        let env = crate::test_env::TestEnv::new("h19-prune-and-late-unauth");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();

        let pic_bytes = make_png(0x42, 128 * 1024);
        let pic_digest = MediaDigest::of_bytes(&pic_bytes);
        let mut host_wb = Workbook::new_blank();
        host_wb.sheet_mut(0).pictures.push(Picture {
            rect: (0, 0, 3, 3),
            part: "xl/media/ephemeral.png".into(),
            data: Some(Arc::new(pic_bytes)),
            ext: "png".into(),
            name: "Ephemeral".into(),
            ..Picture::default()
        });

        let mut host = SheetApp::new_with_context(&ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.app.my_name = "HostH19".into();
        host.wb = host_wb;
        host.start_host();
        host.poll_net();
        let (addr, secret) = host.active_share_addr_and_secret();
        let invite = crate::session_lock::format_share_invite_message(
            "h19.xlsx",
            &addr.unwrap(),
            &secret,
        );

        let mut guest = SheetApp::new_with_context(&ctx, None);
        guest.app.my_name = "GuestH19".into();
        guest.dialogs.collab_chart_app.join_addr = invite;
        guest.join_shared();
        poll_pair_until(
            &mut host,
            &mut guest,
            15,
            "guest joins h19 room",
            |_, g| g.doc.collab.joined_doc && !g.doc.collab.in_snapshot,
        );

        // Simulate Guest having an unhydrated pending request for xl/media/ephemeral.png
        // right as Host deletes it and replaces whitelist.
        let cg = guest.net.as_ref().unwrap().connection_generation();
        guest.wb.sheet_mut(0).pictures[0].data = None;
        guest.doc.collab.media.reset_from_manifest(
            cg,
            true,
            vec![crate::collab_media::ManifestPictureRef {
                part: "xl/media/ephemeral.png".into(),
                sha256: pic_digest.sha256,
                byte_len: pic_digest.byte_len,
                needs_fetch: true,
            }],
            Vec::new(),
            false,
        );
        let dispatched = guest
            .doc
            .collab
            .media
            .next_requests_to_dispatch(Instant::now(), 4);
        assert_eq!(dispatched.len(), 1);
        let inflight_req_id = dispatched[0].req_id;

        // Host deletes the picture (which also revokes its digest via replace_whitelist).
        let patch = CanvasObjectsPatch::prepare_pictures(
            &host.wb,
            0,
            &[],
            Vec::new(),
            "删除图片",
        )
        .unwrap();
        host.submit_canvas_objects_in_room(patch)
            .expect("commit delete picture patch");

        poll_pair_until(
            &mut host,
            &mut guest,
            15,
            "guest applies deletion and prunes obsolete pending media",
            |h, g| {
                h.wb.sheet(0).pictures.is_empty()
                    && g.wb.sheet(0).pictures.is_empty()
                    && !g.doc.collab.media.has_pending()
            },
        );

        // Inject a late MediaAssetFailed (Unauthorized) for that deleted picture's req_id!
        guest.net.as_ref().unwrap().inject_event_for_test(
            NetEvent::MediaAssetFailed {
                conn_gen: cg,
                req_id: inflight_req_id,
                sha256: pic_digest.sha256,
                retryable: false,
                reason: "无权访问该媒体资源".into(),
            },
        );
        guest.poll_net();

        assert_eq!(
            guest.doc.collab.media.failed_count(),
            0,
            "late Unauthorized for deleted picture must never poison failed_count"
        );
        assert!(
            guest
                .doc
                .load
                .notice
                .as_ref()
                .is_none_or(|n| n.tag != Some("collab_media_failed")),
            "late Unauthorized for deleted picture must NOT show collab_media_failed banner"
        );

        // Save-As MUST succeed cleanly (no permanent lockout!).
        let save_path = env.path("h19_save_as_ok.xlsx");
        let target = sheetcore::xlsx::SaveTarget::new_file(&save_path).unwrap();
        crate::doc_io::save::resume_deferred_media_save(&mut *guest, true, Some(target));
        poll_pair_until(
            &mut host,
            &mut guest,
            15,
            "guest Save-As finishes without lockout",
            |_, g| g.tasks.saving.is_none() && save_path.exists(),
        );

        guest.leave_session();
        host.leave_session();
    }
}

#[cfg(test)]
mod save_ocr_h16_m16_tests {
    use super::*;
    use eframe::egui;
    use sheetcore::model::{Cell, Value};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn connect_host_and_guest(
        env: &crate::test_env::TestEnv,
        ctx: &egui::Context,
        shared_path: Option<&std::path::Path>,
    ) -> (Box<SheetApp>, Box<SheetApp>) {
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let mut host = SheetApp::new_with_context(ctx, None);
        let mut guest = SheetApp::new_with_context(ctx, None);
        host.workspace.has_open_workbook = true;
        guest.workspace.has_open_workbook = true;
        host.app.autosave = false;
        guest.app.autosave = false;
        host.doc.collab.auto_share = false;
        guest.doc.collab.auto_share = false;
        if let Some(p) = shared_path {
            host.wb = sheetcore::xlsx::load(p).unwrap();
            guest.wb = sheetcore::xlsx::load(p).unwrap();
        }
        host.start_host();
        let (addr, secret) = host.active_share_addr_and_secret();
        let addr = addr.expect("host addr");
        guest.dialogs.collab_chart_app.join_addr =
            crate::session_lock::format_share_link(&addr, &secret);
        guest.join_shared();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            host.poll_net();
            guest.poll_net();
            if guest.doc.collab.joined_doc
                && !guest.doc.collab.in_snapshot
                && guest.net.as_ref().is_some_and(|n| n.is_live())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guest.doc.collab.joined_doc, "guest must join room");
        (host, guest)
    }

    #[test]
    fn h16_save_rejected_pauses_closing_guest_without_retry_storm() {
        let env = crate::test_env::TestEnv::new("save-ocr-h16-save-rejected");
        let shared = env.path("shared_h16.xlsx");
        let mut init_wb = sheetcore::Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        sheetcore::xlsx::save_atomic(&shared, &init_wb).unwrap();

        let ctx = egui::Context::default();
        let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, Some(&shared));
        let guest_uid = guest.doc_uid;
        guest.wb.dirty = true;
        guest.workspace.pending_tab_closes.push(guest_uid);
        guest.doc.collab.delegated_save_pending = Some((guest_uid, Instant::now()));

        // Deliver SaveRejected to closing guest.
        guest.net.as_ref().unwrap().inject_event_for_test(
            net::NetEvent::SaveRejected {
                reason: "主持人已取消签名保存".into(),
            },
        );
        guest.poll_net();

        assert!(guest.doc.collab.delegated_save_pending.is_none());
        assert_eq!(
            guest.workspace.tab_close_confirm,
            Some(guest_uid),
            "H16: SaveRejected while closing must pause close on the guest tab"
        );
        assert!(
            guest.workspace.pending_tab_closes.is_empty(),
            "H16: pending_tab_closes must be cleared by pause_close"
        );
        assert_eq!(
            guest.workspace.close_save_error.as_deref(),
            Some("主持人已取消签名保存")
        );

        // Stepping advance_save_and_exit repeatedly must NOT re-issue delegated SaveReq.
        for _ in 0..5 {
            crate::doc_io::save::advance_save_and_exit(&mut *guest, &ctx);
            assert!(
                guest.doc.collab.delegated_save_pending.is_none(),
                "H16: advance_save_and_exit must not retry SaveReq after pause_close"
            );
        }

        // Also verify whole-window exit (`save_all_before_exit`) pauses cleanly.
        guest.workspace.tab_close_confirm = None;
        guest.workspace.close_save_error = None;
        guest.workspace.save_all_before_exit = true;
        guest.doc.collab.delegated_save_pending = Some((guest_uid, Instant::now()));
        guest.net.as_ref().unwrap().inject_event_for_test(
            net::NetEvent::SaveRejected {
                reason: "主持人文件被占用".into(),
            },
        );
        guest.poll_net();
        assert!(!guest.workspace.save_all_before_exit);
        assert!(guest.workspace.resume_exit_after_close_choice);
        assert_eq!(guest.workspace.tab_close_confirm, Some(guest_uid));

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn staged_welcome_pauses_unconfirmed_close_before_any_sheet_is_replaced() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("native-join-close");
        let ctx = egui::Context::default();
        let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, None);
        let uid = guest.doc_uid;
        guest.wb.fixture_sheet_mut(0).set(0, 0, Cell {
            value: Value::Number(71.),
            formula: None,
        });
        guest.workspace.pending_tab_closes.push(uid);
        guest.doc.collab.delegated_save_pending = Some((uid, Instant::now()));
        let net = guest.net.as_ref().unwrap();
        assert!(net.supports_native_shift());
        net.inject_event_for_test(net::NetEvent::Connected);
        net.inject_event_for_test(net::NetEvent::Welcome {
            room_id: net.connected_room_id(),
            peers: vec![],
            delta_sync: false,
            clock: 4,
        });
        guest.poll_net();
        assert!(guest.doc.collab.in_snapshot && !guest.doc.collab.joined_doc);
        assert!(guest.doc.collab.delegated_save_pending.is_none());
        assert_eq!(guest.workspace.tab_close_confirm, Some(uid));
        assert!(guest.workspace.pending_tab_closes.is_empty());
        assert!(guest.workspace.close_save_error.as_deref().is_some_and(|s| s.contains("尚未确认保存")));
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(71.));
        guest.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::Denied(
            net::UNCONFIRMED_NATIVE_SOURCE.into(),
        ));
        guest.poll_net();
        assert!(!guest.doc.collab.in_snapshot);
        assert_eq!(guest.doc_uid, uid);
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(71.));
        assert_eq!(guest.workspace.tab_close_confirm, Some(uid));
        host.leave_session();
    }

    #[test]
    fn m16_session_transitions_clear_delegated_save_pending() {
        let env = crate::test_env::TestEnv::new("save-ocr-m16-delegated-clear");
        let p_orig = env.path("orig.xlsx");
        let p_copy = env.path("saved_copy.xlsx");
        let wb0 = sheetcore::Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&p_orig, &wb0).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.doc.collab.auto_share = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(&p_orig).unwrap();
        let uid = app.doc_uid;

        // 1) exit_collab_session_at (no-net LeaveRoom path)
        app.doc.collab.delegated_save_pending = Some((uid, Instant::now()));
        app.leave_session();
        assert!(app.doc.collab.delegated_save_pending.is_none());
        assert!(crate::doc_io::tabs::can_rename_tab(&*app, uid).is_ok());

        // 2) handle_protocol_mismatch_rejection
        app.doc.collab.delegated_save_pending = Some((uid, Instant::now()));
        app.handle_protocol_mismatch_rejection("协议不兼容".into());
        assert!(app.doc.collab.delegated_save_pending.is_none());

        // 3) finish_guest_promotion
        app.doc.collab.delegated_save_pending = Some((uid, Instant::now()));
        app.finish_guest_promotion();
        assert!(app.doc.collab.delegated_save_pending.is_none());

        // 4) exit_parked_collab_session
        app.open_in_new_tab(PathBuf::new());
        if let crate::doc_session::TabSlot::Parked(doc) = &mut app.workspace.tabs[0] {
            doc.state.collab.delegated_save_pending = Some((uid, Instant::now()));
            SheetApp::exit_parked_collab_session(
                doc,
                crate::collab_outbox::SessionExitReason::CloseBackgroundTab,
                None,
                Duration::from_millis(50),
            );
            assert!(doc.state.collab.delegated_save_pending.is_none());
        } else {
            panic!("tab 0 must be parked");
        }
        crate::doc_io::tabs::switch_tab(&mut *app, 0);

        // 5) NetEvent::Welcome on live connection clears stale delegated_save_pending
        let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, Some(&p_orig));
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, Instant::now()));
        guest.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::Welcome {
            room_id: "reconnected-room".into(),
            peers: Vec::new(),
            delta_sync: false,
            clock: 1,
        });
        guest.poll_net();
        assert!(guest.doc.collab.delegated_save_pending.is_none());

        // 6) Save As to a new path clears delegated_save_pending upon poll_save
        app.doc.collab.delegated_save_pending = Some((app.doc_uid, Instant::now()));
        let target = sheetcore::xlsx::SaveTarget::new_file(&p_copy).unwrap();
        crate::doc_io::save::start_document_save_to(
            &mut app.wb,
            &mut app.tasks,
            None,
            true,
            &[],
            None,
            app.doc_gen,
            None,
            Some(target),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.saving.is_some() && Instant::now() < deadline {
            crate::doc_io::save::poll_save(&mut *app);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.tasks.saving.is_none());
        assert!(
            app.doc.collab.delegated_save_pending.is_none(),
            "M16: Save As path change must clear delegated_save_pending"
        );

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn parked_host_resumes_coalesced_save_after_pivot_without_new_input() {
        let env = crate::test_env::TestEnv::new("parked-host-deferred-save");
        let ctx = egui::Context::default();
        let (path, mut host, mut guest) =
            crate::document_tests::sharing_fixes_tests::connect_shared_drive_delegated_pair(
                &env, "ledger.xlsx", crate::document_tests::book(1.0),
            );
        host.app.autosave = false;
        let site = guest.net.as_ref().unwrap().site;
        guest.begin_edit(Some("42".into()));
        assert!(guest.commit_edit(None));
        guest.save(false);
        assert!(guest.doc.collab.delegated_save_pending.is_some());
        let deadline = Instant::now() + Duration::from_secs(8);
        let applying = host.net.as_ref().unwrap().hold_pending_host_write_for_test().unwrap();
        while host.tasks.deferred_save_requests.is_empty() {
            host.poll_net();
            guest.poll_net();
            assert!(Instant::now() < deadline, "guest request never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
        let since = host.tasks.deferred_save_requests[0].3;
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(42.0));
        let (_worker, rx) = std::sync::mpsc::channel();
        host.pivot_ui.bg_rx = Some(rx);
        host.new_document();
        let foreground = host.doc_uid;
        drop(applying);
        host.with_parked_doc_shielded(0, |bg| {
            assert!(bg.doc.calc.parked_pivot.is_some());
            bg.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::SaveRequested {
                site, name: "Guest".into(),
            });
        }).unwrap();
        host.poll_net();
        host.with_parked_doc_shielded(0, |bg| {
            assert_eq!(bg.tasks.deferred_save_requests.len(), 1);
            assert_eq!(bg.tasks.deferred_save_requests[0].3, since);
            assert!(bg.tasks.saving.is_none());
            bg.doc.calc.parked_pivot = None;
        }).unwrap();
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(1.0));

        // No further message or tab switch should be needed.
        while guest.doc.collab.delegated_save_pending.is_some() || guest.wb.dirty {
            host.poll_net_frame(&ctx);
            host.poll_save();
            guest.poll_net();
            assert!(Instant::now() < deadline, "{}", guest.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(host.doc_uid, foreground);
        assert!(host.wb.path.is_none() && host.tasks.last_save_ms.is_none());
        host.with_parked_doc_shielded(0, |bg| {
            assert!(bg.tasks.deferred_save_requests.is_empty());
            assert!(bg.tasks.last_save_ms.is_some() && !bg.wb.dirty);
        }).unwrap();
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(42.0));
        guest.leave_session();
        host.switch_tab(0);
        host.leave_session();
    }

    #[test]
    fn deferred_saves_expire_and_never_cross_connections() {
        let env = crate::test_env::TestEnv::new("expired-host-save");
        let (path, mut host, mut guest) =
            crate::document_tests::sharing_fixes_tests::connect_shared_drive_delegated_pair(
                &env, "expired.xlsx", crate::document_tests::book(1.0),
            );
        let site = guest.net.as_ref().unwrap().site;
        let id = host.net.as_ref().unwrap().handle_id();
        host.begin_edit(Some("33".into()));
        assert!(host.commit_edit(None));
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, Instant::now()));
        host.tasks.deferred_save_requests.extend([
            (id.wrapping_add(1), site, "old".into(), Instant::now()),
            (id, site, "current".into(), Instant::now() - Duration::from_secs(6)),
        ]);
        host.poll_net();
        assert!(host.tasks.deferred_save_requests.is_empty());
        assert!(host.tasks.saving.is_none() && host.wb.dirty);
        let deadline = Instant::now() + Duration::from_secs(5);
        while guest.doc.collab.delegated_save_pending.is_some() {
            guest.poll_net();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(guest.status.contains("请稍后再保存"), "{}", guest.status);
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(1.0));
        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn save_request_never_attaches_to_a_copy_or_another_session() {
        let env = crate::test_env::TestEnv::new("bound-guest-save");
        let mut host = crate::document_tests::app();
        let original = env.path("original.xlsx");
        host.wb.path = Some(original.clone());
        let (net, _) = net::host_for_test(1, "Host", "ledger", "pw");
        let id = net.session_id.clone();
        let cursor = net.current_watermark_cursor();
        assert!(cursor.is_some());
        host.net = Some(net);
        let (_worker, rx) = std::sync::mpsc::channel();
        host.tasks.saving = Some(crate::document_tasks::PendingSave {
            target: env.path("copy.xlsx"), rx, quiet: false, used_dirty_graph: false,
            host: Some((id.clone(), 0, cursor)), original: None, adopted_encryption: None,
        });
        let ask = |host: &mut SheetApp| {
            host.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::SaveRequested {
                site: 2, name: "Guest".into(),
            });
            host.poll_net();
        };
        ask(&mut host);
        assert!(host.tasks.pending_save_requesters.is_empty());
        let pending = host.tasks.saving.as_mut().unwrap();
        pending.target = original.clone();
        pending.original = Some(original);
        pending.host = Some(("old".into(), 0, cursor));
        ask(&mut host);
        assert!(host.tasks.pending_save_requesters.is_empty());
        host.tasks.saving.as_mut().unwrap().host = Some((id.clone(), 0, None));
        ask(&mut host);
        assert!(host.tasks.pending_save_requesters.is_empty());
        host.tasks.saving.as_mut().unwrap().host = Some((id, 0, cursor));
        ask(&mut host);
        assert_eq!(host.tasks.pending_save_requesters, vec![2]);
        assert!(!host.tasks.manual_save_queued);
        host.tasks.saving = None;
        host.leave_session();
    }

    #[test]
    fn interrupted_remote_save_preserves_independent_copy_autosave() {
        let env = crate::test_env::TestEnv::new("independent-guest-save");
        let path = env.path("local-copy.xlsx");
        let mut app = crate::document_tests::app();
        app.app.autosave = true;
        app.workspace.has_open_workbook = true;
        app.wb.path = Some(path.clone());
        app.begin_edit(Some("17".into()));
        assert!(app.commit_edit(None));
        app.doc.collab.delegated_save_pending = Some((app.doc_uid, Instant::now()));
        app.interrupt_delegated_save();
        assert!(app.doc.collab.delegated_save_pending.is_none());
        assert!(app.tasks.autosave_after_detach.is_none());
        app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
        app.tick_autosave(None);
        assert!(app.tasks.saving.is_some());
        let deadline = Instant::now() + Duration::from_secs(8);
        while app.tasks.saving.is_some() {
            app.poll_save();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(17.0));

        app.doc.collab.shared_client_source = Some((app.doc_uid, path));
        app.doc.collab.delegated_save_pending = Some((app.doc_uid, Instant::now()));
        app.interrupt_delegated_save();
        assert_eq!(app.tasks.autosave_after_detach, Some(false));
    }

    #[test]
    fn m16_queued_save_requesters_promoted_on_followup_and_rejected_on_failure() {
        let env = crate::test_env::TestEnv::new("save-ocr-m16-queued-requesters");
        let shared = env.path("shared_m16.xlsx");
        let wb0 = sheetcore::Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&shared, &wb0).unwrap();

        let ctx = egui::Context::default();
        let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, Some(&shared));
        let guest_site = guest.net.as_ref().unwrap().site;

        // Simulate save #1 already in flight on host while newer dirty edits exist.
        let (tx1, rx1) = std::sync::mpsc::channel();
        host.tasks.saving = Some(crate::document_tasks::PendingSave {
            target: shared.clone(),
            rx: rx1,
            quiet: true,
            used_dirty_graph: false,
            host: None,
            original: None,
            adopted_encryption: None,
        });
        host.wb.dirty = true;
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, Instant::now()));

        // Guest SaveReq arrives while save #1 is in flight + wb.dirty == true.
        host.net.as_ref().unwrap().inject_event_for_test(
            net::NetEvent::SaveRequested {
                site: guest_site,
                name: "Guest".into(),
            },
        );
        host.poll_net();

        assert!(host.tasks.manual_save_queued);
        assert!(
            host.tasks.pending_save_requesters.is_empty(),
            "M16: follow-up requester must not be placed into save #1's pending_save_requesters"
        );
        assert_eq!(host.tasks.queued_save_requesters, vec![guest_site]);

        // Save #1 finishes cleanly -> pending_save_requesters taken, queued_save_requesters survives!
        drop(tx1);
        // Simulate Ok completion by directly completing saving=None (keeping queued_save_requesters).
        host.tasks.saving = None;
        assert_eq!(host.tasks.queued_save_requesters, vec![guest_site]);

        // Now force follow-up dispatch via tick_autosave to fail synchronously by placing the same
        // path in another open tab (`other_paths` conflict -> start_document_save returns Err).
        host.open_in_new_tab(PathBuf::new());
        host.wb.path = Some(shared.clone());
        crate::doc_io::tabs::switch_tab(&mut *host, 0);
        assert_eq!(host.tasks.queued_save_requesters, vec![guest_site]);

        crate::doc_io::save::tick_autosave(&mut *host, None);
        assert!(
            host.tasks.queued_save_requesters.is_empty(),
            "M16: failed follow-up dispatch must drain queued_save_requesters"
        );

        // Guest MUST receive SaveRejected over the live room instead of hanging forever!
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && guest.doc.collab.delegated_save_pending.is_some() {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            guest.doc.collab.delegated_save_pending.is_none(),
            "M16: guest must receive SaveRejected when follow-up save dispatch returns Err"
        );

        // Also verify same-path `start_save_bound` promotes `queued_save_requesters` into `pending_save_requesters`.
        host.force_close_tab(1);
        host.tasks.queued_save_requesters = vec![guest_site];
        host.wb.dirty = true;
        host.tasks.start_save(&mut host.wb, shared.clone());
        assert!(host.tasks.queued_save_requesters.is_empty());
        assert_eq!(
            host.tasks.pending_save_requesters,
            vec![guest_site],
            "M16: start_save_bound on same path must promote queued_save_requesters"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while host.tasks.saving.is_some() && Instant::now() < deadline {
            crate::doc_io::save::poll_save(&mut *host);
            std::thread::sleep(Duration::from_millis(10));
        }

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn legacy_filter_intro_keeps_local_seconds_but_allows_an_ordinary_day() {
        use crate::test_env::FixtureSheets as _;
        use net::NetEvent;
        use sheetcore::cell_shift_patch::CellShiftOverlay;
        use sheetcore::sort_filter::{DateClock, DateGroupItem, Filter};
        use sheetcore::sync::negotiate_with_current;
        use sheetcore::table::Table;
        use sheetcore::{Workbook, xlsx};

        let env = crate::test_env::TestEnv::new("guest-time-intro");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let second = DateClock::Second(9, 0, 30);
        let day = DateClock::Unspecified;
        let range = (0, 0, 2, 0);
        let criteria = |clock| {
            let mut f = Filter::new(0, 0, 2, 0);
            f.date_groups.insert(0, vec![DateGroupItem {
                year: 2024, month: Some(1), day: Some(1), clock,
            }]);
            f
        };
        let selected = |wb: &Workbook| {
            wb.sheet(0).filter_for_range(range)
                .and_then(|f| f.date_groups.get(&0))
                .and_then(|v| v.first()).map(|g| g.clock)
        };
        let mut model = Workbook::new_blank();
        let style = model.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd hh:mm:ss".into(), ..Default::default()
        });
        let sh = model.fixture_sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("Stamp".into()), formula: None });
        for (r, seconds) in [(1, 32430.0), (2, 32440.0)] {
            sh.set(r, 0, Cell { value: Value::Number(45292.0 + seconds / 86400.0), formula: None });
            sh.set_style(r, 0, style);
        }
        model.apply_filter_for_range(0, range, Some(criteria(second))).unwrap();
        assert!(!model.sheet(0).hidden_rows.contains(&1));
        assert!(model.sheet(0).hidden_rows.contains(&2));
        let path = env.path("clock.xlsx");
        xlsx::save_atomic(&path, &model).unwrap();
        let saved = xlsx::load(&path).unwrap();
        assert_eq!(selected(&saved), Some(second));
        assert!(!saved.dirty);
        // Real modern pair on the same file. The following legacy welcomes are synthetic.
        for (mode, local) in [("sheet", second), ("table", second), ("delta", second), ("day", day)] {
            let shared = (mode == "sheet").then_some(path.as_path());
            let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, shared);
            if shared.is_some() {
                assert_eq!(selected(&guest.wb), Some(second), "current host retained seconds");
            }
            assert!(guest.net.as_ref().unwrap().supports_filter_time());
            guest.wb = saved.clone();
            if mode == "table" {
                let sh = guest.wb.fixture_sheet_mut(0);
                sh.filter = None;
                sh.tables.push(Table {
                    name: "Records".into(), display: "Records".into(), range,
                    columns: vec!["Stamp".into()], column_ids: vec![1], totals_fns: vec!["none".into()],
                    filter: Some(Box::new(criteria(local))), ..Default::default()
                });
            }
            if mode == "day" {
                guest.wb.apply_filter_for_range(0, range, Some(criteria(day))).unwrap();
                guest.wb.dirty = false;
            }
            let delta_sync = mode == "delta";
            if !delta_sync {
                guest.doc.collab.shift_intro.room_id.clear();
            }
            let mut legacy = guest.wb.clone();
            legacy.apply_filter_for_range(0, range, Some(criteria(day))).unwrap();
            let overlay = CellShiftOverlay::capture(&legacy);
            assert!(!overlay.has_filter_time());
            assert_eq!(selected(&legacy), Some(day));
            assert!(!legacy.sheet(0).hidden_rows.contains(&2));
            assert_eq!(selected(&guest.wb), Some(local));
            let before_rows = guest.wb.sheet(0).hidden_rows.clone();
            let n = guest.net.as_ref().unwrap();
            let old = sheetcore::sync::negotiate_protocol(14, 13, 13, 13);
            n.set_protocol_negotiation_for_test(Some(old));
            n.inject_event_for_test(NetEvent::Connected);
            n.inject_event_for_test(NetEvent::Welcome {
                room_id: n.connected_room_id(), peers: vec![], delta_sync, clock: 2,
            });
            n.inject_event_for_test(NetEvent::ProtocolUpgradeNotice {
                negotiation: old, message: "第 13 代".into(),
            });
            n.inject_event_for_test(NetEvent::CellShiftOverlay {
                seq: 0, overlay: std::sync::Arc::new(overlay),
            });
            guest.poll_net();
            if local == second {
                assert!(!guest.doc.collab.joined_doc, "{mode}");
                assert_eq!(selected(&guest.wb), Some(second), "{mode}");
                if delta_sync {
                    assert!(guest.doc.collab.in_snapshot);
                    // The reader has already advanced before the UI processes the end marker.
                    guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(
                        Some(negotiate_with_current(14, 13)),
                    );
                }
            }
            guest.net.as_ref().unwrap().inject_event_for_test(NetEvent::SnapshotDone);
            guest.poll_net();
            assert!(!guest.doc.collab.in_snapshot);
            if local == second {
                assert!(guest.net.is_none() && !guest.doc.collab.joined_doc, "{mode}");
                assert_eq!(selected(&guest.wb), Some(second), "{mode}");
                assert_eq!(guest.wb.sheet(0).hidden_rows, before_rows, "{mode}");
                assert!(!guest.wb.dirty);
                assert!(guest.status.contains("时分秒"), "{}", guest.status);
            } else {
                assert!(guest.net.is_some() && guest.doc.collab.joined_doc);
                assert_eq!(selected(&guest.wb), Some(day));
            }
            guest.leave_session();
            host.leave_session();
        }
    }

    #[test]
    fn legacy_layout_intro_keeps_local_pages_and_only_the_unsent_normal_cell() {
        use crate::test_env::FixtureSheets as _;
        use net::NetEvent;
        use sheetcore::sync::{Op, ValueWire, negotiate_with_current};
        use sheetcore::cell_shift_patch::CellShiftOverlay;
        let env = crate::test_env::TestEnv::new("layout-guest-reconnect");
        let ctx = egui::Context::default();
        // Only the setting of the old generation and the snapshot frames are simulated.
        // A real, clean local workbook already contains both areas. No Welcome replay is allowed.
        {
            let path = env.path("layout-intro.xlsx");
            let mut source = sheetcore::Workbook::new_blank();
            let sh = source.fixture_sheet_mut(0);
            sh.page.print_area = Some((0, 0, 1, 1));
            sh.page.print_area_union = vec![(0, 0, 1, 1), (6, 1, 8, 2)];
            sh.page_dirty = true;
            sh.set(0, 0, Cell { value: Value::Number(37.), formula: None });
            sheetcore::xlsx::save_atomic(&path, &source).unwrap();
            let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, None);
            guest.wb = sheetcore::xlsx::load(&path).unwrap();
            assert!(!guest.wb.dirty);
            assert_eq!(guest.wb.sheet(0).page.print_areas().len(), 2);
            guest.doc.collab.shift_intro.room_id.clear();
            let n = guest.net.as_ref().unwrap();
            n.set_protocol_negotiation_for_test(Some(sheetcore::sync::negotiate_protocol(14, 13, 13, 13)));
            n.inject_event_for_test(NetEvent::Connected);
            n.inject_event_for_test(NetEvent::Welcome {
                room_id: n.connected_room_id(), peers: vec![], delta_sync: false, clock: 2,
            });
            n.inject_event_for_test(NetEvent::CellShiftOverlay {
                seq: 0, overlay: std::sync::Arc::new(CellShiftOverlay::capture(&host.wb)),
            });
            n.inject_event_for_test(NetEvent::SnapshotDone);
            guest.poll_net();
            assert!(guest.net.is_none());
            assert_eq!(guest.wb.sheet(0).page.print_area_union, source.sheet(0).page.print_area_union);
            assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(37.));
            assert!(!guest.wb.dirty);
            assert!(guest.status.contains("多区打印"), "{}", guest.status);
            host.leave_session();
        }
        // A live pair establishes its ordinary baseline before the controlled old handshake.
        for (successor, delta_sync) in [(false, false), (false, true), (true, false)] {
            let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, None);
            let uid = guest.doc_uid;
            let n = guest.net.as_ref().unwrap();
            let room = n.connected_room_id();
            assert!(!room.is_empty());
            assert_eq!(guest.doc.collab.shift_intro.room_id, room);
            let start = n.acked_op_ts().max(guest.doc.collab.peer.as_ref().unwrap().clock) + 100;
            let page = &mut guest.wb.fixture_sheet_mut(0).page;
            page.print_area = Some((0, 0, 1, 1));
            page.print_area_union = vec![(0, 0, 1, 1), (6, 1, 8, 2)];
            let original = page.clone();
            let welcome = || NetEvent::Welcome {
                room_id: if successor { format!("{room}-old") } else { room.clone() }, peers: vec![], delta_sync, clock: 8,
            };
            let post = |g: &mut SheetApp, ev| {
                g.net.as_ref().unwrap().inject_event_for_test(ev);
                g.poll_net();
            };
            // Model two local sort cells followed by an edit just outside [start, start+2).
            for (i, (row, num)) in [(0u32, 1.), (1, 2.), (3, 77.)].into_iter().enumerate() {
                let peer = guest.doc.collab.peer.as_mut().unwrap();
                assert!(peer.apply(Op {
                    site: peer.site, sheet: 0, row, col: 0, ts: start + i as u64,
                    value: ValueWire::Number(num), formula: None,
                }));
                guest.wb.fixture_sheet_mut(0).set(row, 0, Cell {
                    value: Value::Number(num), formula: None,
                });
            }
            guest.wb.dirty = true;
            let clocks = vec![(start, start + 2)];
            guest.net.as_mut().unwrap().resume_sort_clocks(clocks.clone());
            post(&mut guest, NetEvent::Disconnected("断开".into()));
            assert!(guest.doc.collab.room_lost && guest.doc.collab.joined_doc);
            // net.rs emits Connected immediately before Welcome, possibly in a separate frame.
            post(&mut guest, NetEvent::Connected);
            assert!(!guest.doc.collab.joined_doc, "inter-frame editing must stay gated");
            let old = sheetcore::sync::negotiate_protocol(14, 13, 13, 13);
            assert!(old.is_allowed());
            guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(old));
            post(&mut guest, welcome());
            assert!(guest.doc.collab.in_snapshot && !guest.doc.collab.joined_doc);
            assert_eq!(guest.wb.sheet(0).value(3, 0), Value::Number(77.));
            post(&mut guest, NetEvent::ProtocolUpgradeNotice {
                negotiation: old, message: "第 13 代".into(),
            });
            if !delta_sync {
                let mut legacy = sheetcore::Workbook::new_blank();
                legacy.fixture_sheet_mut(0).page.print_area = original.print_area;
                post(&mut guest, NetEvent::CellShiftOverlay {
                    seq: 0, overlay: std::sync::Arc::new(CellShiftOverlay::capture(&legacy)),
                });
            }
            if successor {
                // The latest connection may already be newer than the queued introduction.
                guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(
                    Some(negotiate_with_current(14, 13)),
                );
            }
            post(&mut guest, NetEvent::SnapshotDone);
            assert!(guest.net.is_none());
            assert!(!guest.doc.collab.in_snapshot && !guest.doc.collab.joined_doc);
            assert_eq!(uid, guest.doc_uid);
            assert_eq!(guest.wb.sheet(0).page, original);
            assert_eq!(guest.wb.sheet(0).value(3, 0), Value::Number(77.));
            assert!(guest.wb.dirty);
            assert!(guest.status.contains("多区打印"), "{}", guest.status);
            let (owner, ops) = guest.doc.collab.rejoin_outbox.as_ref().expect("pending original input");
            assert_eq!(*owner, uid);
            assert_eq!(ops.len(), 1);
            assert_eq!((ops[0].row, ops[0].col, ops[0].ts), (3, 0, start + 2));
            assert!(matches!(&ops[0].value, ValueWire::Number(v) if *v == 77.));
            assert_eq!(guest.doc.collab.rejoin_outbox_meta.as_ref().unwrap().coord.room_id, room);
            guest.leave_session();
            host.leave_session();
        }
    }

    #[test]
    fn connected_before_interrupted_native_intro_keeps_only_the_unsent_normal_cell() {
        use crate::test_env::FixtureSheets as _;
        use net::NetEvent;
        use sheetcore::sync::{Op, ValueWire};
        let env = crate::test_env::TestEnv::new("native-connected-reconnect");
        let ctx = egui::Context::default();
        for mode in ["disconnect", "close", "deny", "stale", "repeat", "before-welcome"] {
            let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, None);
            let uid = guest.doc_uid;
            let n = guest.net.as_ref().unwrap();
            assert!(n.supports_native_shift());
            let room = n.connected_room_id();
            let start = n.acked_op_ts().max(guest.doc.collab.peer.as_ref().unwrap().clock) + 100;
            let welcome = || NetEvent::Welcome {
                room_id: room.clone(), peers: vec![], delta_sync: false, clock: 8,
            };
            let post = |g: &mut SheetApp, ev| {
                g.net.as_ref().unwrap().inject_event_for_test(ev);
                g.poll_net();
            };
            // Model two local sort cells followed by an edit just outside [start, start+2).
            for (i, (row, num)) in [(0u32, 1.), (1, 2.), (3, 77.)].into_iter().enumerate() {
                let peer = guest.doc.collab.peer.as_mut().unwrap();
                assert!(peer.apply(Op {
                    site: peer.site, sheet: 0, row, col: 0, ts: start + i as u64,
                    value: ValueWire::Number(num), formula: None,
                }));
                guest.wb.fixture_sheet_mut(0).set(row, 0, Cell {
                    value: Value::Number(num), formula: None,
                });
            }
            guest.wb.dirty = true;
            let clocks = vec![(start, start + 2)];
            guest.net.as_mut().unwrap().resume_sort_clocks(clocks.clone());
            post(&mut guest, NetEvent::Disconnected("断开".into()));
            assert!(guest.doc.collab.room_lost && guest.doc.collab.joined_doc);
            // net.rs emits Connected immediately before Welcome, possibly in a separate frame.
            post(&mut guest, NetEvent::Connected);
            assert!(!guest.doc.collab.joined_doc, "inter-frame editing must stay gated");
            if mode != "before-welcome" {
                post(&mut guest, welcome());
                assert!(guest.doc.collab.in_snapshot && !guest.doc.collab.joined_doc);
                assert_eq!(guest.net.as_ref().unwrap().rejoin_sort_clock_ranges(), clocks);
            }
            let terminal = match mode {
                "disconnect" | "before-welcome" => NetEvent::Disconnected("再次断开".into()),
                "close" => NetEvent::HostClosing { site: 1, session: room.clone() },
                "deny" => NetEvent::Denied(net::UNCONFIRMED_NATIVE_SOURCE.into()),
                "stale" => {
                    guest.doc_gen = guest.doc_gen.wrapping_add(1);
                    NetEvent::SnapshotDone
                }
                "repeat" => welcome(), // synthetic defensive branch, not a normal second wire Welcome
                _ => unreachable!(),
            };
            post(&mut guest, terminal);
            assert_eq!(guest.doc_uid, uid);
            assert!(!guest.doc.collab.in_snapshot);
            assert_eq!(guest.wb.sheet(0).value(3, 0), Value::Number(77.));
            if matches!(mode, "disconnect" | "close" | "before-welcome") {
                assert!(guest.doc.collab.joined_doc && guest.doc.collab.room_lost, "{mode}");
                let net = guest.net.as_ref().unwrap();
                assert!(net.takeover.intro.is_empty() && net.takeover.native_intro_epoch.is_none());
                assert!(net.takeover.reconnecting_guest.is_none());
                assert_eq!(net.sort_clock_ranges(), clocks);
                guest.stash_own_ops_for_rejoin();
            } else {
                assert!(guest.net.is_none(), "{mode}");
            }
            let (owner, cells) = guest.doc.collab.rejoin_outbox.as_ref()
                .unwrap_or_else(|| panic!("discarded the ordinary edit on {mode}"));
            assert_eq!(*owner, uid);
            assert_eq!(cells.len(), 1);
            assert!(matches!(&cells[0].value, ValueWire::Number(v) if *v == 77.));
            let got: Vec<_> = cells.iter().map(|op| (op.row, op.col, op.ts)).collect();
            assert_eq!(got, vec![(3, 0, start + 2)], "{mode}");
            guest.leave_session();
            host.leave_session();
        }
    }

    #[test]
    fn interrupted_native_snapshot_restores_the_sort_filter_and_offline_session() {
        let env = crate::test_env::TestEnv::new("native-sort-reconnect");
        let ctx = egui::Context::default();
        let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, None);
        let ranges = vec![(5_000, 5_002)];
        let n = guest.net.as_mut().unwrap();
        n.resume_sort_clocks(ranges.clone());
        n.inject_event_for_test(net::NetEvent::Welcome {
            room_id: n.connected_room_id(),
            peers: vec![],
            delta_sync: false,
            clock: 8,
        });
        guest.poll_net();
        let n = guest.net.as_ref().unwrap();
        assert!(guest.doc.collab.in_snapshot && !guest.doc.collab.joined_doc);
        assert!(n.sort_clock_ranges().is_empty());
        assert_eq!(n.rejoin_sort_clock_ranges(), ranges);
        n.inject_event_for_test(net::NetEvent::Disconnected("再次断开".into()));
        guest.poll_net();
        assert!(!guest.doc.collab.in_snapshot && !guest.doc.collab.snapshot_is_delta);
        assert!(guest.doc.collab.joined_doc && guest.doc.collab.room_lost);
        let n = guest.net.as_ref().unwrap();
        assert!(n.takeover.intro.is_empty() && n.takeover.native_intro_epoch.is_none());
        assert_eq!(n.sort_clock_ranges(), ranges);
        assert_eq!(n.rejoin_sort_clock_ranges(), ranges);
        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn m17_welcome_clears_local_sort_ranges_on_room_switch_and_full_snapshot() {
        let env = crate::test_env::TestEnv::new("m17-welcome-clears-sort-ranges");
        let ctx = egui::Context::default();
        let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, None);

        // Simulate a local sort on the guest in Room 1 recording a high timestamp range.
        guest.wb.sheets[0].set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(10.0), formula: None });
        guest.wb.sheets[0].set(1, 0, sheetcore::Cell { value: sheetcore::Value::Number(20.0), formula: None });
        guest.doc.collab.peer.as_mut().unwrap().clock = 5_000;
        let _ = guest.broadcast_line_permutation(
            0,
            ((0, 0, 1, 0), false, vec![1, 0]),
            [(0u32, 0u32, false), (1, 0, false)].into_iter(),
        );
        assert!(
            !guest.net.as_ref().unwrap().sort_clock_ranges().is_empty(),
            "sort must record local_sort_ranges before room switch"
        );

        // Simulate failover `Welcome` into a different room (low clock = 10, delta_sync = false).
        guest.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::Welcome {
            room_id: "new-room-after-failover".into(),
            peers: vec![(1, "NewHost".into(), 1), (2, "Guest".into(), 2)],
            delta_sync: false,
            clock: 10,
        });
        guest.poll_net();

        assert!(
            guest.net.as_ref().unwrap().sort_clock_ranges().is_empty(),
            "M17: Welcome switching rooms / resetting full snapshot must clear stale local_sort_ranges"
        );

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn h12_guest_post_save_compaction_preserves_deleted_tombstones_and_lww_tiebreaks() {
        let env = crate::test_env::TestEnv::new("h12-guest-post-save-compaction");
        let ctx = egui::Context::default();
        let (mut host, mut guest) = connect_host_and_guest(&env, &ctx, None);
        let room_id = guest.doc.collab.shift_intro.room_id.clone();

        // Populate >= 16,384 overlay entries on guest so Saved triggers post-save compaction,
        // including (0, 0) deleted at ts=500 and (0, 1) won by site 5 at (ts=505, site=5).
        {
            let peer = guest.doc.collab.peer.as_mut().unwrap();
            for r in 0..16_400u32 {
                let op = sheetcore::sync::Op {
                    site: 1,
                    sheet: 0,
                    row: r,
                    col: 2,
                    ts: 100,
                    value: sheetcore::sync::ValueWire::Number(r as f64),
                    formula: None,
                };
                peer.apply(op);
                guest.wb.sheets[0].set(
                    r,
                    2,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(r as f64),
                        formula: None,
                    },
                );
            }
            peer.apply(sheetcore::sync::Op {
                site: 1,
                sheet: 0,
                row: 0,
                col: 0,
                ts: 500,
                value: sheetcore::sync::ValueWire::Empty,
                formula: None,
            });
            guest.wb.sheets[0].remove(0, 0);
            peer.apply(sheetcore::sync::Op {
                site: 5,
                sheet: 0,
                row: 0,
                col: 1,
                ts: 505,
                value: sheetcore::sync::ValueWire::Text("Winner".into()),
                formula: None,
            });
            guest.wb.sheets[0].set(
                0,
                1,
                sheetcore::Cell {
                    value: sheetcore::Value::Text("Winner".into()),
                    formula: None,
                },
            );
        }
        guest.wb.dirty = false;

        guest.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::Saved {
            room_id,
            acked_op_ts: 505,
            clock: 505,
            watermark_seq: None,
            biff8: None,
            ooxml_charts: None,
            ooxml_revision: None,
        });
        guest.poll_net();

        let peer = guest.doc.collab.peer.as_mut().unwrap();
        let base = peer.cells.baseline().expect("guest overlay must compact into BaselineBook");
        assert_eq!(base.compacted_floor_ts, 505);
        assert_eq!(base.site, sheetcore::sync::COMPACTED_BASELINE_SITE);
        assert_eq!(peer.cells.overlay_len(), 1, "only the mark of the cleared cell stays");
        assert!(peer.clock >= 505);

        // Delayed op (ts=400 < 500) must NOT resurrect deleted cell (0, 0)!
        assert!(
            !peer.apply(sheetcore::sync::Op {
                site: 2,
                sheet: 0,
                row: 0,
                col: 0,
                ts: 400,
                value: sheetcore::sync::ValueWire::Text("Zombie".into()),
                formula: None,
            }),
            "H12: delayed op must not resurrect compacted deleted cell"
        );
        // Equal-timestamp op (ts=505, site=3) must NOT overturn site=5's "Winner"!
        assert!(
            !peer.apply(sheetcore::sync::Op {
                site: 3,
                sheet: 0,
                row: 0,
                col: 1,
                ts: 505,
                value: sheetcore::sync::ValueWire::Text("Loser".into()),
                formula: None,
            }),
            "H12: equal-timestamp op must not invert compacted baseline LWW tiebreak"
        );
        // Newer op (ts=506) MUST still win!
        assert!(peer.apply(sheetcore::sync::Op {
            site: 3,
            sheet: 0,
            row: 0,
            col: 0,
            ts: 506,
            value: sheetcore::sync::ValueWire::Text("Fresh".into()),
            formula: None,
        }));

        guest.leave_session();
        host.leave_session();
    }
}

#[cfg(test)]
mod m3x_i_media {
    use super::*;

    use crate::test_env::{FixtureSheets as _, TestEnv};
    use sheetcore::{
        Workbook,
        pic::{MediaDigest, Picture},
        tx::CanvasObjectsPatch,
        xlsx,
    };
    use std::time::{Duration, Instant};
    fn images(mb: usize, count: u32) -> (Box<SheetApp>, Vec<MediaDigest>) {
        let mut host = SheetApp::new_with_context(&egui::Context::default(), None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.app.autosave = false;
        host.app.prefs.autorecover = false;
        host.app.prefs.backup_enabled = false;
        host.app.my_name = "Host".into();
        host.wb = Workbook::new_blank();
        let mut expected = Vec::new();
        for i in 0..count {
            let mut data = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(3, 2, image::Rgba([88, 26, i as u8, 255]))
                .write_to(&mut data, image::ImageFormat::Png)
                .unwrap();
            let mut bytes = data.into_inner();
            bytes.resize(mb * 1024 * 1024, 0x6d);
            let d = Arc::new(bytes);
            expected.push(MediaDigest::of_arc(&d));
            host.wb.fixture_sheet_mut(0).pictures.push(Picture {
                rect: (i * 5, 0, i * 5 + 4, 4),
                part: format!("xl/media/big{i}.png"),
                data: Some(d),
                ext: "png".into(),
                name: format!("Picture{i}"),
                ..Default::default()
            });
        }
        host.start_host();
        host.poll_net();
        assert!(host.net.as_ref().is_some_and(|n| n.hosting));
        (host, expected)
    }
    fn wait(h: &mut SheetApp, count: usize) {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            h.poll_net();
            if h.wb.sheet(0).pictures.len() == count
                && h.net.as_ref().is_none_or(|n| !n.pending_structure())
            {
                return;
            }
            assert!(Instant::now() < end, "count={count}, {}", h.status);
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    fn delete(h: &mut SheetApp, n: usize, large: bool) {
        let patch = CanvasObjectsPatch::prepare_pictures(&h.wb, 0, &[], Vec::new(), "删除图片").unwrap();
        assert_eq!(patch.deleted_unlined_picture_digests().len(), if large { n } else { 0 });
        h.submit_canvas_objects_in_room(patch).unwrap();
        wait(h, 0);
        assert_eq!(h.undo.depth(), (1, 0));
    }
    fn restore(mb: usize, n: u32, exit: bool) {
        let env = TestEnv::new("m3x-i13");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let (mut h, expected) = images(mb, n);
        delete(&mut h, n as usize, mb > 8);
        if exit {
            h.leave_session();
            assert!(h.net.is_none());
        }
        h.do_undo(false);
        wait(&mut h, n as usize);
        let check = |w: &Workbook| {
            let parts = &w.sheet(0).pictures;
            assert_eq!(parts.len(), n as usize);
            for (i, (p, d)) in parts.iter().zip(&expected).enumerate() {
                let restored = w.read_picture_bytes(p).unwrap_or_else(|| panic!("media missing at {i}"));
                assert!(MediaDigest::of_bytes(&restored) == *d, "media mismatch at {i}");
            }
        };
        check(&h.wb);
        assert_eq!(h.undo.depth(), (0, 1));
        let out = env.path("pictures.xlsx");
        xlsx::save_atomic(&out, &h.wb).unwrap();
        check(&xlsx::load(&out).unwrap());
        if !exit {
            h.leave_session();
        }
    }
    #[test]
    fn m3x654_detaching_host_keeps_the_single_unsaved_picture_undoable() {
        restore(1, 1, true);
        restore(9, 1, false);
        restore(9, 1, true);
    }
    #[test]
    fn m3x719_one_deletion_restores_every_large_picture_even_over_the_cache_budget() {
        restore(9, 14, false);
        restore(9, 22, false);
    }
    #[test]
    fn m3x676_history_release_drops_unused_active_media_without_flushing_the_cache() {
        let env = TestEnv::new("m3x676");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let (mut h, _) = images(9, 1);
        let cat = h.net.as_ref().unwrap().host_media_catalog().unwrap();
        assert_eq!(cat.allowed_len(), 1);
        delete(&mut h, 1, true);
        h.do_undo(false);
        wait(&mut h, 1);
        assert_eq!(cat.allowed_len(), 1);
        h.do_undo(true);
        wait(&mut h, 0);
        h.undo.clear();
        for _ in 0..24 {
            h.poll_net();
            h.drain_collab_outbox_frame();
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(h.wb.sheet(0).pictures.is_empty());
        assert_eq!(h.undo.depth(), (0, 0));
        assert_eq!(
            cat.allowed_len(),
            0,
            "active media entries are not the bounded LRU {:?}",
            cat.lru_stats()
        );
        h.leave_session();
    }
}
