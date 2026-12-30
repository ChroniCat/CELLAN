//! A table owns its criteria. Concurrent filter changes on other tables must not
//! participate in the comparison or replace their settings during undo.
use crate::SheetApp;
use sheetcore::cell_shift_patch::OverlayFilter;
use sheetcore::sync::SheetMetaKind;

impl SheetApp {
    /// Update only the acknowledged filter, so an unrelated local change to the
    /// same sheet (for example a table style) still prevents delegated saving.
    pub(crate) fn mark_table_filter_synced(
        &mut self,
        sheet: usize,
        name: &str,
        range: (u32, u32, u32, u32),
    ) {
        let Some(sh) = self.wb.sheets.get(sheet) else {
            return;
        };
        let key = (self.doc_uid, sh.identity);
        let Some((tables, primary, hidden)) = self.doc.collab.synced_tables.get_mut(&key) else {
            if !sh.tables_dirty {
                self.doc.collab.synced_tables.insert(
                    key,
                    (sh.tables.clone(), sh.filter.clone(), sh.hidden_rows.clone()),
                );
            }
            return;
        };
        let Some(src) = sh
            .tables
            .iter()
            .find(|t| t.name == name && t.filter_range() == Some(range))
        else {
            return;
        };
        let Some(dst) = tables
            .iter_mut()
            .find(|t| t.name == name && t.filter_range() == Some(range))
        else {
            return;
        };
        dst.filter.clone_from(&src.filter);
        if primary.as_ref().is_some_and(|f| f.range == range)
            || (primary.is_none() && sh.filter.as_ref().is_some_and(|f| f.range == range))
        {
            *primary = sh.filter.as_ref().filter(|f| f.range == range).cloned();
        }
        *hidden = sh.hidden_rows.clone();
    }

    /// Update only the acknowledged ordinary worksheet filter and filter-hidden rows,
    /// preserving detection of unrelated local table edits for delegated saving.
    pub(crate) fn mark_sheet_filter_synced(&mut self, sheet: usize) {
        let Some(sh) = self.wb.sheets.get(sheet) else {
            return;
        };
        let key = (self.doc_uid, sh.identity);
        if let Some((tables, primary, hidden)) = self.doc.collab.synced_tables.get_mut(&key) {
            if let Some(prev_primary) = primary.as_ref()
                && let Some(dst) = tables
                    .iter_mut()
                    .find(|t| t.filter_range() == Some(prev_primary.range))
                && dst.filter.is_none()
                && sh
                    .tables
                    .iter()
                    .find(|t| t.name == dst.name && t.filter_range() == Some(prev_primary.range))
                    .is_some_and(|src| src.filter.as_deref() == Some(prev_primary))
            {
                dst.filter = Some(Box::new(prev_primary.clone()));
            }
            *primary = sh.filter.clone();
            *hidden = sh.hidden_rows.clone();
        } else if !sh.tables_dirty {
            self.doc.collab.synced_tables.insert(
                key,
                (sh.tables.clone(), sh.filter.clone(), sh.hidden_rows.clone()),
            );
        }
    }

    /// Compute the narrow `RecalcScope` needed after `hidden_rows` visibility changes
    /// on `sheet` so `SUBTOTAL` / `AGGREGATE` formulas converge cleanly via `tx_exec`.
    pub(crate) fn visibility_scope_for_sheet(&self, sheet: usize) -> sheetcore::tx::RecalcScope {
        use sheetcore::tx::RecalcScope;
        if self.doc.calc.deps_built && self.doc.calc.pending_dep_updates.is_empty() {
            match self.doc.calc.deps.visibility_seeds(sheet) {
                Some(seeds) if seeds.is_empty() => RecalcScope::None,
                Some(seeds) => RecalcScope::Cells(seeds),
                None => RecalcScope::Full,
            }
        } else {
            RecalcScope::Full
        }
    }

    pub(crate) fn accept_table_filter_request(
        &mut self,
        site: u32,
        conn: u64,
        revision: usize,
        sheet: usize,
        kind: SheetMetaKind,
    ) {
        let Some(net) = self.net.as_ref().filter(|net| net.hosting) else {
            return;
        };
        let author = Some((site, conn, revision));
        let unsupported_time = kind.needs_filter_time() && !net.supports_filter_time();
        match &kind {
            SheetMetaKind::TableFilter {
                name,
                range,
                before,
                visibility,
                ..
            } => {
                let Some(sh) = self.wb.sheets.get(sheet).filter(|sh| {
                    sh.tables
                        .iter()
                        .any(|t| t.name == *name && t.filter_range() == Some(*range))
                }) else {
                    net.publish_table_filter(sheet, author, None, false);
                    return;
                };
                let current = sh.filter_for_range(*range);
                let stale_visibility = visibility.as_deref().map_or(sh.in_place_advanced_filter, |v| {
                    v.before_adv != sh.in_place_advanced_filter
                        || v.before_rows != sh.hidden_rows.intervals()
                });
                if unsupported_time
                    || stale_visibility
                    || current.map(OverlayFilter::capture).as_ref() != before.as_deref()
                    || sh
                        .protection
                        .as_ref()
                        .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::AutoFilter))
                {
                    let correction = SheetMetaKind::table_filter(name, *range, None, current)
                        .with_table_visibility(sh.in_place_advanced_filter, &sh.hidden_rows,
                            sh.in_place_advanced_filter, &sh.hidden_rows);
                    net.publish_table_filter(sheet, author, Some(correction), false);
                    return;
                }
                if net.publish_table_filter(sheet, author, Some(kind.clone()), true) {
                    self.apply_remote_sheet_meta(sheet, kind, false, true, self.only_shared_cell_edits());
                }
            }
            SheetMetaKind::SheetFilter {
                before,
                after,
                before_hidden,
                ..
            } => {
                if sheet >= self.wb.sheets.len() {
                    net.publish_sheet_filter(sheet, author, None, false);
                    return;
                }
                if unsupported_time
                    || !net.supports_sheet_filter_sync()
                    || !self.wb.check_sheet_filter_cas(
                        sheet,
                        before.as_deref(),
                        after.as_deref(),
                        before_hidden.as_deref(),
                    )
                {
                    let correction = self.wb.capture_sheet_filter_correction(sheet);
                    net.publish_sheet_filter(sheet, author, correction, false);
                    return;
                }
                if net.publish_sheet_filter(sheet, author, Some(kind.clone()), true) {
                    self.apply_remote_sheet_meta(sheet, kind, false, true, self.only_shared_cell_edits());
                }
            }
            _ => {}
        }
    }

    /// Record only the acknowledged Gen 6 peer-equality metadata field(s) so delegated save
    /// receipt coverage reflects synced changes without masking unrelated local dirty state.
    pub(crate) fn mark_peer_eq_meta_synced(
        &mut self,
        sheet: usize,
        kind: &SheetMetaKind,
        layout_ok_before: bool,
    ) {
        let doc_uid = self.doc_uid;
        match kind {
            SheetMetaKind::Freeze(_) => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    self.doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default()
                        .freeze = Some(sh.freeze);
                }
            }
            SheetMetaKind::PageSetup { .. } => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    self.doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default()
                        .page = Some(sh.page.clone());
                }
            }
            SheetMetaKind::Outline { .. } => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    let key = (doc_uid, sh.identity);
                    if sh.outline_pr_dirty {
                        self.doc
                            .collab
                            .synced_structural_meta
                            .entry(key)
                            .or_default()
                            .outline_pr = Some((
                            sh.outline_summary_below,
                            sh.outline_summary_right,
                            sh.outline_symbols,
                        ));
                    }
                    if sh.layout_dirty {
                        self.mark_sheet_layout_synced(sheet, layout_ok_before);
                    }
                }
            }
            SheetMetaKind::Sparklines { .. } => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    self.doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default()
                        .sparklines = Some(sh.sparklines.clone());
                }
            }
            SheetMetaKind::TabColor { .. } => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    self.doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default()
                        .tab_color = Some(sh.tab_color);
                }
            }
            SheetMetaKind::Scenarios { .. } => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    self.doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default()
                        .scenarios = Some(sheetcore::sync::ScenarioState::capture(sh));
                }
            }
            SheetMetaKind::IgnoredErrors(_) => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    self.doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default()
                        .ignored_errors = Some(sh.ignored_errors.clone());
                }
            }
            SheetMetaKind::SheetView { .. } => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    self.doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default()
                        .sheet_view = Some((sh.show_gridlines, sh.show_headings));
                }
            }
            SheetMetaKind::SheetProtection { .. } => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    let entry = self
                        .doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default();
                    if sh.protect_dirty {
                        entry.protection = Some(sh.protection.clone());
                    }
                    if sh.protected_ranges_dirty {
                        entry.protected_ranges = Some(sh.protected_ranges.clone());
                    }
                }
            }
            // An unsaved local write-reservation change is not on the host, so nothing covers it.
            SheetMetaKind::WorkbookProtection { .. } if !self.wb.file_sharing_dirty => {
                self.doc.collab.synced_wb_protection = Some(Box::new((
                    doc_uid,
                    self.wb.protection.clone(),
                    self.wb.file_sharing.clone(),
                )));
            }
            SheetMetaKind::ClearOpenPassword { .. } => {
                if self.wb.encryption.is_none() {
                    self.doc.collab.synced_open_password_cleared = Some(doc_uid);
                }
            }
            SheetMetaKind::CalcSettings { .. } => {
                self.doc.collab.synced_calc_settings =
                    Some((doc_uid, self.wb.capture_calc_settings()));
            }
            SheetMetaKind::ExternalLinks { .. } => {
                let (links, removed) = self.wb.capture_external_links();
                self.doc.collab.synced_external_links = Some((doc_uid, links, removed));
            }
            SheetMetaKind::ExternalSources { .. } => {
                self.doc.collab.synced_external_sources =
                    Some((doc_uid, self.wb.capture_external_sources()));
            }
            SheetMetaKind::LegacyArrays { .. } => {
                if let Some(sh) = self.wb.sheets.get(sheet) {
                    self.doc
                        .collab
                        .synced_structural_meta
                        .entry((doc_uid, sh.identity))
                        .or_default()
                        .arrays = Some(sh.arrays.clone());
                }
            }
            _ => {}
        }
    }

    /// Host arbitration for Gen 6 peer-equality metadata requests: enforces online Gen 6 room
    /// support, CAS, password verification, and `ProtOp` rules before publishing redacted frames.
    pub(crate) fn accept_peer_eq_meta_request(
        &mut self,
        site: u32,
        conn: u64,
        revision: usize,
        sheet: usize,
        kind: SheetMetaKind,
    ) {
        let Some(net) = self.net.as_ref().filter(|net| net.hosting) else {
            return;
        };
        let author = Some((site, conn, revision));
        if !net.supports_peer_eq_meta() || self.wb.sheet_meta_admission(sheet, &kind).is_err() {
            let correction = if matches!(kind, SheetMetaKind::ClearOpenPassword { .. })
                && self.wb.encryption.is_none()
            {
                Some(SheetMetaKind::ClearOpenPassword {
                    password: String::new(),
                })
            } else {
                self.wb.capture_meta_correction(sheet, &kind)
            };
            net.publish_peer_eq_meta(sheet, author, correction, false, false);
            return;
        }
        let include_sender = matches!(kind, SheetMetaKind::ClearOpenPassword { .. });
        let redacted = kind.redacted();
        if net.publish_peer_eq_meta(
            sheet,
            author,
            Some(redacted.clone()),
            true,
            include_sender,
        ) {
            self.apply_remote_sheet_meta(
                sheet,
                redacted,
                false,
                true,
                self.only_shared_cell_edits(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::{Cell, Value, Workbook, sort_filter::Filter, table::Table};

    const LEFT: (u32, u32, u32, u32) = (3, 0, 6, 0);
    const RIGHT: (u32, u32, u32, u32) = (3, 3, 6, 3);

    fn baseline(wb: &mut Workbook) {
        let sh = wb.sheet_mut(0);
        for (name, range, values) in [
            ("LeftRegion", LEFT, ["X", "N", "X"]),
            ("RightRegion", RIGHT, ["Y", "Y", "N"]),
        ] {
            let mut table = Table {
                name: name.into(),
                display: name.into(),
                range,
                columns: vec![name.into()],
                column_ids: vec![1],
                ..Default::default()
            };
            let filter = Filter::new(range.0, range.1, range.2, range.3);
            if range == LEFT {
                sh.filter = Some(filter);
            } else {
                table.filter = Some(Box::new(filter));
            }
            sh.tables.push(table);
            for (r, value) in std::iter::once(name).chain(values).enumerate() {
                sh.set(
                    range.0 + r as u32,
                    range.1,
                    Cell {
                        value: Value::Text(value.into()),
                        formula: None,
                    },
                );
            }
        }
        sh.hidden_rows_user.insert(8);
    }

    fn keep(app: &mut SheetApp, range: (u32, u32, u32, u32), text: &str) {
        let sh = app.wb.sheet_mut(0);
        let rows = sh.hidden_rows.clone();
        let dirty = sh.filter_dirty;
        let filter = sh.filter_for_range_mut(range).unwrap();
        let before = filter.clone();
        filter
            .allows
            .insert(range.1, [text.to_owned()].into_iter().collect());
        app.recalc_filter_hidden_on(0);
        app.record_filter_undo_for_range("按表筛选", Some(before), rows, dirty, false, range);
    }

    fn visible_state(app: &SheetApp, left: bool, right: bool) -> bool {
        let sh = app.wb.sheet(0);
        sh.filter_for_range(LEFT)
            .is_some_and(|f| f.has_any_active() == left)
            && sh
                .filter_for_range(RIGHT)
                .is_some_and(|f| f.has_any_active() == right)
            && sh.hidden_rows.contains(&5) == left
            && sh.hidden_rows.contains(&6) == right
            && !sh.hidden_rows.contains(&4)
            && sh.hidden_rows_user.contains(&8)
    }

    #[test]
    fn room_table_filters_concurrent_undo_late_join_and_reconnect_keep_independent_criteria() {
        let env = crate::test_env::TestEnv::new("room-table-filters");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
        guest.doc.collab.shared_client_source = Some((guest.doc_uid, guest.wb.path.clone().unwrap()));
        assert!(guest.net.as_ref().unwrap().supports_table_filters());
        // Same worksheet, overlapping rows, no delivery between the two edits.
        keep(&mut host, LEFT, "X");
        keep(&mut guest, RIGHT, "Y");
        until(&mut host, &mut guest, |h, g| {
            visible_state(h, true, true) && visible_state(g, true, true)
        });
        assert!(guest.host_receipt_covers_workbook());
        guest.wb.sheet_mut(0).tables[0]
            .style_name
            .push_str(" local");
        assert!(
            !guest.host_receipt_covers_workbook(),
            "a local style is outside the filter receipt"
        );
        guest.wb.sheet_mut(0).tables[0].style_name = host.wb.sheet(0).tables[0].style_name.clone();
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            visible_state(h, true, false) && visible_state(g, true, false)
        });
        assert!(guest.apply_undo(true), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            visible_state(h, true, true) && visible_state(g, true, true)
        });
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            visible_state(h, false, true) && visible_state(g, false, true)
        });
        assert!(host.apply_undo(true), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            visible_state(h, true, true) && visible_state(g, true, true)
        });

        let mut late = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let addr = &guest.net.as_ref().unwrap().addr;
        late.net =
            Some(crate::net::join(3, "Late".into(), "doc".into(), addr, "sort".into()).unwrap());
        late.doc.collab.peer = Some(sheetcore::sync::Peer::new(3));
        until(&mut host, &mut late, |_, g| {
            g.doc.collab.joined_doc && !g.doc.collab.in_snapshot && visible_state(g, true, true)
        });
        late.leave_session();

        guest.net.as_ref().unwrap().disconnect_socket_for_test();
        until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |_, g| {
            !g.doc.collab.room_lost && g.doc.collab.joined_doc && !g.doc.collab.in_snapshot && visible_state(g, false, true)
        });
        assert_eq!(
            guest.wb.sheet(0).filter_for_range(RIGHT),
            host.wb.sheet(0).filter_for_range(RIGHT)
        );
        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn room_table_filters_stale_same_table_change_is_corrected_and_undo_is_refused() {
        let env = crate::test_env::TestEnv::new("room-table-filter-conflict");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
        keep(&mut host, RIGHT, "Y");
        keep(&mut guest, RIGHT, "N");
        until(&mut host, &mut guest, |h, g| {
            visible_state(h, false, true)
                && visible_state(g, false, true)
                && g.status.contains("已恢复主持人")
        });
        let history = guest.undo.depth();
        assert!(!guest.apply_undo(false));
        assert_eq!(guest.undo.depth(), history);
        assert!(visible_state(&guest, false, true));
        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn room_table_filters_unsendable_change_rolls_back_before_recording_history() {
        let env = crate::test_env::TestEnv::new("room-table-filter-limit");
        let (host, mut guest) = sort_apps_with_baseline(&env, baseline);
        let previous = guest.undo.top_undo_id();
        keep(
            &mut guest,
            LEFT,
            &"a".repeat(sheetcore::sync::MAX_THREAD_ENTRY_TEXT_BYTES + 1),
        );
        assert!(visible_state(&guest, false, false));
        assert!(visible_state(&host, false, false));
        assert_eq!(guest.undo.top_undo_id(), previous);
    }

    #[test]
    fn room_table_filter_wire_requires_matching_table_range_and_column() {
        let mut filter = Filter::new(RIGHT.0, RIGHT.1, RIGHT.2, RIGHT.3);
        filter
            .allows
            .insert(RIGHT.1, ["Y".into()].into_iter().collect());
        let wire = SheetMetaKind::table_filter("区域", RIGHT, None, Some(&filter));
        assert!(wire.valid(0));
        let json = serde_json::to_vec(&wire).unwrap();
        assert_eq!(
            serde_json::from_slice::<SheetMetaKind>(&json).unwrap(),
            wire
        );
        assert!(!SheetMetaKind::table_filter("区域", LEFT, None, Some(&filter)).valid(0));
        filter
            .allows
            .insert(LEFT.1, ["X".into()].into_iter().collect());
        assert!(!SheetMetaKind::table_filter("区域", RIGHT, None, Some(&filter)).valid(0));
    }
}
