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
        let Some((tables, primary)) = self.doc.collab.synced_tables.get_mut(&(self.doc_uid, sh.identity))
        else {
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
    }

    pub(crate) fn accept_table_filter_request(
        &mut self,
        site: u32,
        conn: u64,
        revision: usize,
        sheet: usize,
        kind: SheetMetaKind,
    ) {
        let SheetMetaKind::TableFilter {
            name,
            range,
            before,
            ..
        } = &kind
        else {
            return;
        };
        let Some(net) = self.net.as_ref().filter(|net| net.hosting) else {
            return;
        };
        let author = Some((site, conn, revision));
        let Some(sh) = self.wb.sheets.get(sheet).filter(|sh| {
            sh.tables
                .iter()
                .any(|t| t.name == *name && t.filter_range() == Some(*range))
        }) else {
            net.publish_table_filter(sheet, author, None, false);
            return;
        };
        let current = sh.filter_for_range(*range);
        if current.map(OverlayFilter::capture).as_ref() != before.as_deref()
            || sh
                .protection
                .as_ref()
                .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::AutoFilter))
        {
            let correction = SheetMetaKind::table_filter(name, *range, None, current);
            net.publish_table_filter(sheet, author, Some(correction), false);
            return;
        }
        if net.publish_table_filter(sheet, author, Some(kind.clone()), true) {
            self.apply_remote_sheet_meta(sheet, kind, false, true, self.only_shared_cell_edits());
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
        let filter = sh.filter_for_range_mut(range).unwrap();
        let before = filter.clone();
        filter
            .allows
            .insert(range.1, [text.to_owned()].into_iter().collect());
        app.recalc_filter_hidden_on(0);
        app.record_filter_undo_for_range("按表筛选", Some(before), rows, range);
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
