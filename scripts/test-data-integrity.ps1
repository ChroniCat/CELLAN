# This gate is also callable on its own. It does not sign or publish a build.
$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
$targetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo "target" }
$runDir = Join-Path $targetRoot ("data-integrity-" + [guid]::NewGuid().ToString("N"))
$prior = @{}
Push-Location $repo
try {
    foreach ($key in @("LOCALAPPDATA", "TEMP", "TMP")) {
        $prior[$key] = [Environment]::GetEnvironmentVariable($key, "Process")
        $dir = Join-Path $runDir $key
        [void][IO.Directory]::CreateDirectory($dir)
        [Environment]::SetEnvironmentVariable($key, $dir, "Process")
    }
    $cargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (-not (Test-Path -LiteralPath $cargo)) { $cargo = "cargo" }

    function Invoke-RequiredTests([string[]]$Target, [string[]]$Names) {
        # libtest accepts multiple substring filters. Verify every expected name
        # in its result as cargo also exits successfully when zero tests match.
        $output = @(& $cargo test --locked --offline @Target -- --test-threads=1 @Names)
        $exitCode = $LASTEXITCODE
        $output | ForEach-Object { Write-Host $_ }
        if ($exitCode -ne 0) { throw "Data integrity tests failed ($exitCode) for $Target" }
        foreach ($name in $Names) {
            $pattern = "^test (?:\S+::)?" + [regex]::Escape($name) + " \.\.\. ok$"
            if (-not ($output -cmatch $pattern)) { throw "Required data integrity test did not pass: $name" }
        }
    }

    Invoke-RequiredTests @("-p", "sheetcore", "--lib") @(
        "m41_rebase_keeps_conflicting_and_untargeted_spills_owned",
        "retiring_anchor_with_literal_and_style_tail_writes_replays_in_either_order",
        "manual_cut_keeps_cached_formula_results_on_wire_and_through_undo",
        "native_xlsb_import_reads_brt_calc_prop_full_precision",
        "transform_text_in_rect_uses_authored_input_and_skips_spills_and_non_text",
        "tx_commit_contract_is_exact_across_noop_style_value_mixed_rich_and_remote")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "release_192_fixes") @(
        "excel_precision_and_truncation_caches_survive_save_and_reopen",
        "displayed_precision_respects_formats_inputs_and_cross_sheet_dependents",
        "xlinks_break_link_renumbers_names_cf_and_dv")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "workbook_save_conflicts") @(
        "stale_xlsx_save_retains_new_sheet_and_cells_and_allows_save_as",
        "breaking_book_freezes_its_named_operand_and_preserves_numeric_table_headers",
        "save_as_uses_the_approved_destination_version",
        "native_xls_keeps_its_opened_generation_across_repeated_saves",
        "text_and_generic_exports_preserve_a_newer_destination",
        "folder_export_preserves_a_concurrent_directory_and_cleans_failed_staging")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "signed_save_as") @(
        "neither_an_open_signed_document_nor_an_unrelated_workbook_can_replace_a_signed_target")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "excel_multiselect_export") @(
        "a_macro_enabled_source_keeps_its_original_project_in_an_xlsm_copy")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "gap4_data_tools") @(
        "native_data_table_10001_recalculates_all_scenarios_and_persists_formulas")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "format_contracts") @(
        "cat3_biff8_grid_text_note_formula_and_protection_limits_preserve_original_bytes",
        "cat3_biff8_lossy_overwrite_incomplete_stream_and_inplace_guard_preserve_original_bytes",
        "cat2_xlsx_imported_pivot_structural_location_sync_and_page_fields_s0_s1_s2_s3")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "m41_integrity") @(
        "m41_ordinary_spill_clear_all_restores_tail_style",
        "m41_spill_style_history_ignores_recalc_but_respects_literal_conflicts",
        "m41_rebased_spill_replacement_survives_manual_save_and_recalc",
        "m41_spill_save_after_clear",
        "m41_spill_undo_batch")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "m4_cross_invariants") @(
        "m4_core_spill_blank_noop_clear_all_blocker_undo_and_foreign_dynamic_roundtrip")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "m5_input_semantics") @(
        "input_state_distinguishes_all_origins_and_same_display_value_ownership",
        "ordinary_and_declared_dynamic_arrays_overwrite_clear_undo_redo_and_save_reopen",
        "ordinary_and_compressed_history_strict_equivalence_on_dynamic_spill_edits",
        "ordinary_and_compressed_history_equivalence_on_spill_pure_style_edits_and_conflicts",
        "undo_conflict_rejects_regenerated_spill_tail_when_expecting_authored_literal",
        "compressed_history_preserves_styled_spill_tail_redo_and_style_conflict_parity")
    Invoke-RequiredTests @("-p", "app", "--no-default-features", "--features", "glow", "--bin", "app") @(
        "m41_replace_disconnect_host_leave",
        "m41_replace_disconnect_guest_leave",
        "m41_replace_disconnect_guest_navigation",
        "m41_replace_disconnect_parked_tab_close",
        "m41_replace_disconnect_direct_window_drop",
        "m41_replace_disconnect_active_tab_close",
        "m41_replace_disconnect_host_after_ui_queue_drained",
        "m41_replace_spill_tail_undo_restores_formula_ownership",
        "m41_replace_does_not_overwrite_a_concurrent_same_value_spill_edit",
        "m41_paste_permission_format_only_respects_locked_hidden_cells",
        "m41_paste_permission_wps_width_change_is_checked_before_cell_writes",
        "m41_paste_permission_sparse_styles_use_effective_cross_book_ids",
        "m41_edit_and_sort_broadcast_only_authored_spill_inputs",
        "m41_paste_permission_dense_rejects_batch_but_allows_values_and_same_styles",
        "m41_paste_permission_special_checks_actual_format_and_skipped_blanks",
        "m41_paste_permission_deferred_and_streaming_do_not_clear_before_denial",
        "m41_paste_permission_wps_and_badge_keep_the_accepted_paste",
        "m41_paste_permission_external_formats_do_not_commit_cells_or_merges",
        "m41_paste_permission_cut_checks_source_format_before_clearing",
        "m41_paste_permission_merge_only_change_is_atomic",
        "m41_paste_permission_rich_only_change_requires_format_cells",
        "m41_paste_permission_whole_column_checks_the_changed_styles",
        "m41_ai_cross_sheet_denial_leaves_live_room_and_style_pool_untouched",
        "m41_ai_checks_value_and_format_permissions_per_target",
        "m41_ai_tab_preflight_preserves_pending_user_edit",
        "m41_import_receiver_expires_with_target_document",
        "m41_formula_replace_rechecks_font_filter_after_index_scan",
        "m41_import_switch",
        "m41_ai_partial",
        "m41_mixed_permission",
        "m41_style_undo_other_value",
        "m41_replace_switch",
        "m41_rich_copy",
        "m41_whole_column_rich_only_change_has_history",
        "m41_rich_paste_options_keep_snapshot_and_undo_identical_literals",
        "m41_rich_special_transposes_tiles_skips_blanks_and_hidden_rows",
        "m41_stale_match",
        "m3b_same_value_spill_tail_overwrite_syncs_to_peer_and_reverts_cleanly",
        "background_pdf_exports_preserve_a_file_created_after_selection",
        "save_and_exit_refuses_to_overwrite_another_open_document",
        "imported_ods_stays_intact_through_autosave_and_manual_save_as",
        "macro_save_as_never_redirects_to_an_unselected_sibling",
        "save_as_worker_keeps_a_target_created_after_selection",
        "ctrl_s_preserves_external_changes_and_save_as_keeps_local_work",
        "plain_room_cut_rejects_new_destination_lease_without_saving_partial_move",
        "plain_room_cut_commits_then_undo_and_redo_restore_both_cells",
        "room_record_drag_commits_links_foreign_formula_and_history_together",
        "cut_invoice_link_across_sheets_preserves_source_and_destination_on_undo",
        "insert_drag_keeps_record_and_foreign_references_in_one_undo",
        "wide_dedup_compares_every_selected_column_and_moves_the_whole_record",
        "large_dedup_moves_a_metadata_only_last_column_with_its_record",
        "guarded_reorder_requires_capable_room_members_before_writing_or_joining",
        "legacy_guest_cannot_write_individual_cells_to_a_new_room_before_its_first_record_transaction",
        "legacy_host_without_record_transactions_is_refused_before_snapshot",
        "record_capable_client_can_still_use_v2_text_frames",
        "sorting_and_dedup_send_format_only_cells_and_empty_tails_to_a_peer",
        "room_dedup_new_lease_or_changed_kept_record_leaves_every_row_intact_after_save",
        "room_dedup_and_sort_move_invoice_link_and_reject_the_entire_conflicting_undo",
        "sort_invoice_links_save_and_history",
        "sort_rectangular_links_preserve_coverage",
        "pivot_refresh_expansion_preserves_adjacent_formula_after_save",
        "pivot_refresh_updates_getpivotdata_and_downstream_through_save",
        "pivot_batch_refresh_all_large_reports_save_and_history",
        "merge_external_invoice_uses_recalculated_amount_before_values_only_copy",
        "right_side_panels_must_use_ui_kit_side_panel_card",
        "scroll_areas_must_set_auto_shrink",
        "ui_modules_must_not_call_bare_value_display",
        "legacy_pivot_v1_v2_must_not_reappear",
        "sheet_get_mut_two_arg_prod_ratchet",
        "tx_guardrail_no_bypassed_forbidden_undo_or_defined_names",
        "raw_undo_push_outside_tx_exec_ratchet",
        "raw_wb_dirty_outside_tx_exec_ratchet",
        "app_wb_sheet_mut_prod_ratchet",
        "legacy_parked_doc_must_not_reappear",
        "sheet_app_top_level_field_ratchet",
        "no_new_impl_sheet_app_files_ratchet",
        "sync_hello_bool_flag_governance_ratchet",
        "collab_broadcast_must_use_authored_input_ratchet",
        "collab_voluntary_exit_must_use_unified_session_exit_ratchet",
        "m5_migrated_families_and_visibility_boundary_ratchet",
        "m3b_guardrail_no_manual_ai_cell_batch_broadcast_bypass",
        "m52_trim_prototype_protected_sheet_rejection_and_access_requirements_leave_zero_residue",
        "m52_trim_prototype_collab_lock_conflict_rejects_with_zero_residue",
        "m52_trim_prototype_noop_leaves_dirty_undo_doc_gen_and_peer_untouched",
        "m52_trim_prototype_dynamic_array_undo_redo_and_live_tcp_convergence",
        "m52_commit_guard_rejects_doc_switch_and_sheet_identity_drift_without_side_effects",
        "m52_tx_collab_sync_exhaustive_consumption_and_remote_applied_zero_echo",
        "m53a_unified_access_requirements_atomic_zero_residue_across_content_format_width_and_cut_source",
        "m53a_sparse_large_and_whole_column_non_materialized_preflight_commit_undo_and_collab",
        "m53a_paste_cut_family_zero_raw_undo_and_dirty_ratchet_locked",
        "m53b_protected_sheet_permission_separation_and_atomic_zero_residue",
        "m53b_collab_lock_conflict_rejects_all_fill_clear_drag_entries_with_zero_residue",
        "m53b_dynamic_array_spill_tail_fill_clear_move_copy_undo_redo_and_authored_broadcast",
        "m53b_strict_noop_never_marks_dirty_pushes_undo_bumps_doc_gen_or_broadcasts",
        "m53c_protected_sheet_format_replace_refused_atomically_zero_residue",
        "m53c_async_replace_commit_guard_intercepts_doc_switch_and_sheet_drift_zero_residue",
        "collab_outbox_frame_budget_t_minus_1_t_and_t_plus_1_boundaries",
        "collab_outbox_preserves_commit_order_ts_and_fifo_across_overlapping_commits",
        "collab_outbox_drops_mismatched_doc_or_session_and_preserves_unsent_on_transport_fail",
        "collab_outbox_commit_order_prevents_causality_inversion_in_live_room",
        "collab_outbox_five_voluntary_exit_paths_deliver_and_report_reasons",
        "collab_outbox_exit_bounded_timeout_disconnected_and_rejected_outcomes",
        "collab_outbox_cross_doc_and_session_isolation",
        "m55_trim_selected_cells_ribbon_e2e_multi_sel_protection_locks_undo_xlsx_and_tcp_outbox",
        "m55_cross_entry_semantic_equivalence_s0_s1_s2_s3_xlsx_and_tcp",
        "m55_cross_entry_rejection_atomicity_protection_format_and_collab_lock",
        "m55_threshold_async_replace_t_minus_1_t_t_plus_1",
        "m55_threshold_collab_outbox_frame_budget_t_minus_1_t_t_plus_1",
        "m55_threshold_cow_batch_history_t_minus_1_t_t_plus_1",
        "m55_threshold_sync_async_recalc_and_style_chunk_t_minus_1_t_t_plus_1")
    Write-Host "[gate] All required data integrity regressions passed."
} finally {
    foreach ($key in $prior.Keys) {
        [Environment]::SetEnvironmentVariable($key, $prior[$key], "Process")
    }
    if ((Split-Path -Parent ([IO.Path]::GetFullPath($runDir))) -eq $targetRoot -and (Test-Path -LiteralPath $runDir)) {
        Remove-Item -LiteralPath $runDir -Recurse -Force
    }
    Pop-Location
}
