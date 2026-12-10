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

    $verifiedNames = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    function Invoke-RequiredTests([string[]]$Target, [string[]]$Names) {
        # libtest accepts multiple substring filters. Verify every expected name
        # in its result as cargo also exits successfully when zero tests match.
        $output = @(& $cargo test --locked --offline @Target -- --test-threads=1 @Names)
        $exitCode = $LASTEXITCODE
        $output | ForEach-Object { Write-Host $_ }
        if ($exitCode -ne 0) { throw "Data integrity tests failed ($exitCode) for $Target" }
        # Substring filters may select an additional ignored test alongside a passing one.
        # This gate has no optional probes. Require the libtest summary as well as each name.
        $summaries = @($output -cmatch '^test result: ok\. \d+ passed; 0 failed; 0 ignored;')
        if ($summaries.Count -ne 1 -or ($output -cmatch '^test \S+ \.\.\. ignored(?:,.*)?$')) {
            throw "Missing summary or ignored data integrity tests for $Target"
        }
        foreach ($name in $Names) {
            $pattern = "^test (?:\S+::)?" + [regex]::Escape($name) + " \.\.\. ok$"
            if (@($output -cmatch $pattern).Count -ne 1) { throw "Expected exactly one passing data integrity test: $name" }
            if (!$verifiedNames.Add($name)) { throw "Duplicate required test: $name" }
        }
    }

    Invoke-RequiredTests @("-p", "sheetcore", "--lib") @(
        "flashfill::planning::tests::flash_fill_source_scope_and_grouped_summaries",
        "flashfill::planning::tests::flash_fill_vertical_totals_and_unrelated_notes",
        "flashfill::planning::tests::flash_fill_parallel_order_sparse_retry_and_cancellation",
        "flashfill::planning::tests::flash_fill_display_text_and_unrelated_column_survive_fast_path",
        "tx::tests::ordered_and_repeated_cell_batches_preserve_first_touch_and_history",
        "tx::tests::dense_literal_batch_shares_audit_until_partial_undo",
        "tx::tests::dense_batch_threshold_and_sparse_changes_keep_history_compact",
        "flashfill::planning::tests::flash_fill_sparse_remote_sources_exclude_sibling_targets",
        "flashfill::planning::tests::flash_fill_repeated_headers_and_bold_data",
        "flashfill::planning::tests::flash_fill_previews_and_financial_ambiguity",
        "flashfill::planning::tests::flash_fill_wrapped_vertical_summary_formulas",
        "flashfill::planning::tests::flash_fill_summary_formulas_preserve_detail_rows",
        "flashfill::planning::tests::flash_fill_source_totals_option_preserves_protected_rows",
        "flashfill::planning::tests::flash_fill_dynamic_sample_finds_rare_late_divergence",
        "flashfill::ranked_tests::ranked_financial_numbers_keep_sign_precision_and_percent",
        "flashfill::ranked_tests::ranked_fields_respect_mixed_delimiters_and_numeric_boundaries",
        "flashfill::ranked_tests::ranked_labels_follow_reordering_and_skip_ambiguous_rows",
        "flashfill::ranked_tests::ranked_context_amounts_and_mask_stay_inside_one_field",
        "flashfill::ranked_tests::ranked_chinese_context_rejects_unclear_sentences",
        "flashfill::ranked_tests::ranked_mixed_formats_require_matching_examples",
        "flashfill::ranked_tests::ranked_mask_never_returns_unmasked_short_values",
        "flashfill::ranked_tests::ranked_candidates_are_distinct_and_obey_all_examples",
        "flashfill::planning::tests::flash_fill_disconnected_columns_empty_selection_and_full_column",
        "flashfill::planning::tests::flash_fill_protects_hidden_formulas_arrays_spills_merges_and_summaries",
        "flashfill::planning::tests::flash_fill_header_and_discrete_rows_borrow_only_real_examples",
        "flashfill::planning::tests::flash_fill_single_row_multiple_columns_and_retry_stay_in_bounds",
        "flashfill::planning::tests::flash_fill_retry_compares_unrounded_underlying_value",
        "flashfill::planning::tests::flash_fill_does_not_truncate_long_ranges_and_cancels_before_commit",
        "guest_write_permissions_and_clock_are_checked_against_room_state",
        "appending_dxfs_keeps_existing_prefixed_entries_intact",
        "empty_dxf_slots_keep_indices_and_empty_lists_end_immediately",
        "saving_new_dxf_skips_nested_xf_extensions_and_keeps_empty_slots",
        "prefixed_validation_ignores_nested_and_commented_anchors",
        "validation_only_save_preserves_duplicate_dxf_indices",
        "validation_only_save_skips_nested_data_bar_extensions",
        "preexisting_dxfs_survive_when_sheet_without_cf_blocks_adds_new_cf_rule",
        "m41_rebase_keeps_conflicting_and_untargeted_spills_owned",
        "retiring_anchor_with_literal_and_style_tail_writes_replays_in_either_order",
        "manual_cut_keeps_cached_formula_results_on_wire_and_through_undo",
        "native_xlsb_import_reads_brt_calc_prop_full_precision",
        "transform_text_in_rect_uses_authored_input_and_skips_spills_and_non_text",
        "tx_commit_contract_is_exact_across_noop_style_value_mixed_rich_and_remote",
        "biff8_saved_receipt_and_row_op_rebase_roundtrip_and_compat",
        "overlay_propagates_biff8_source_and_row_ops_to_shared_peer_but_not_blank_guest",
        "skips_straddling_merges_and_retains_the_full_extent_of_empty_columns",
        "wps_all_52_shapes_and_rich_properties_roundtrip_ooxml",
        "shape_capabilities_cover_all_52_shapes_and_match_geometry_and_ooxml",
        "imported_shape_guides_survive_xlsx_rewrites_and_fresh_export",
        "shape_geometry_edits_replace_imported_guides_without_reviving_stale_values",
        "wps_unit_scaling_and_bang_escape_formats",
        "all_catalog_presets_format_and_inspect_cleanly",
        "simple_fill_pattern_xlsx_fresh_delta_and_biff8_roundtrip",
        "general_wide_columns_preserve_tiny_nonzero_values",
        "table_calculated_column_formulas_match_ordered_insertions",
        "subtotal_inserts_keep_cross_sheet_ranges_and_biff8_journal_in_sync",
        "general_display_caps_wide_precision_and_shortens_decimals_for_narrow_cols")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "audit_extra_dist") @(
        "dated_cash_flows_keep_amounts_and_dates_on_the_same_row",
        "ols_limits_scratch_and_work_before_solving",
        "db_skips_full_periods_and_prorates_first_and_last")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "save_failure_injection") @(
        "injected_step_failures_do_not_report_success")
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
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "biff8_cfb_wps_compat") @(
        "relocatable_cfb_path_allowlist_and_denylist",
        "revision_log_validator_accepts_empty_headers_and_rejects_active_changes",
        "wps_etextdata_validates_wps12_tail_and_rejects_malformed_records",
        "wps_style_checksum_matches_all_repo_wps_fixtures_and_extends_xfs_cleanly",
        "xls_read_classifies_modeled_notes_and_autofilter_objs_vs_unmodeled_shapes",
        "cfb_relocatability_and_seamless_open_gate_for_revision_log_wps12_and_opaque_streams")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "biff8_cf12_structural") @(
        "condfmt12_and_cf12_all_types_insert_and_delete_rows_roundtrip",
        "cross_sheet_cf12_3d_refs_shift_when_target_sheet_inserts_or_deletes_rows",
        "cf12_and_condfmt12_with_continue_records_relocate_cleanly",
        "cf12_fail_closed_guards_reject_malformed_overflow_and_continue_frt",
        "features_xls_cf12_colorscale_insert_and_delete_rows_end_to_end")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "biff8_incremental_patch") @(
        "biff8_manual_range_overflow_is_refused_but_structural_pinning_survives_resaves",
        "biff8_pattern_fills_roundtrip_fresh_and_incremental_without_xf_growth",
        "formula_edits_shrfmla_master_slave_split_cross_sheet_and_xlfn_roundtrip",
        "style_edits_append_xfs_sync_xfcrc_and_etextdata_preserve_streams_and_save_twice",
        "layout_merges_freeze_zoom_and_existing_note_text_roundtrip",
        "combined_insert_rows_with_formula_style_and_layout_in_one_save",
        "fail_closed_guards_leave_original_sha256_unchanged")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "m41_integrity") @(
        "m41_ordinary_spill_clear_all_restores_tail_style",
        "m41_spill_style_history_ignores_recalc_but_respects_literal_conflicts",
        "m41_rebased_spill_replacement_survives_manual_save_and_recalc",
        "m41_spill_save_after_clear",
        "m41_spill_undo_batch")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "m4_cross_invariants") @(
        "m4_core_spill_blank_noop_clear_all_blocker_undo_and_foreign_dynamic_roundtrip")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "m5_input_semantics") @(
        "m5_audit_cow_blank_style_change_conflicts_with_new_input",
        "m5_audit_cow_keeps_recalculated_tails_derived_after_unrelated_edit",
        "m5_audit_cow_rejects_style_conflict_without_intervening_recalc",
        "m5_audit_cow_undo_restores_styled_blocker_after_recalc",
        "m5_audit_paste_widths_replay_atomically_with_cells_and_meta",
        "m5_audit_redo_rejects_new_spill_matching_a_prior_literal",
        "m5_audit_unordered_spill_overwrites_are_classified_once_by_both_constructors",
        "input_state_distinguishes_all_origins_and_same_display_value_ownership",
        "ordinary_and_declared_dynamic_arrays_overwrite_clear_undo_redo_and_save_reopen",
        "ordinary_and_compressed_history_strict_equivalence_on_dynamic_spill_edits",
        "ordinary_and_compressed_history_equivalence_on_spill_pure_style_edits_and_conflicts",
        "undo_conflict_rejects_regenerated_spill_tail_when_expecting_authored_literal",
        "compressed_history_preserves_styled_spill_tail_redo_and_style_conflict_parity")
    Invoke-RequiredTests @("-p", "sheetcore", "--test", "pivot_filter_conditions") @(
        "renamed_axis_filters_match_preview_and_drill_through",
        "mixed_week_labels_have_a_stable_custom_order",
        "custom_list_sort_wildcard_search_counts_and_calc_field_value_sort_filter")
    Invoke-RequiredTests @("-p", "app", "--no-default-features", "--features", "glow", "--bin", "app") @(
        "merge_preserves_all_note_owners_through_undo_redo_and_save",
        "merge_confirm_dialog_actions_join_text_cancel_and_across",
        "merge_confirmation_is_scoped_to_document_sheet_rect_and_content",
        "merge_undo_and_redo_broadcast_to_second_client_preserving_its_new_merge",
        "join_display_text_requires_live_consent_for_formulas_and_numbers",
        "join_display_text_guards_hidden_and_reformatted_text",
        "audit_pivot_cell_protection_ctrl_a_full_delete_and_ctx_menu",
        "guest_sheet_tab_delete_is_denied_before_relay_or_metadata_mutation",
        "guest_clock_jump_is_denied_before_ack_commit_and_snapshot",
        "transient_disconnect_resumes_via_watermark_without_resending_baseline",
        "preauth_deadline_covers_every_fragment_of_hello",
        "http_header_deadline_covers_every_fragment_of_a_line",
        "about_version_shows_build_commit_and_full_version",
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
        "g6_guard_engine_detects_shutdown_after_flush_and_ignores_comments_strings_tests",
        "replace_write_eligibility_protects_formulas_pivots_protected_sheets_empty_fill_and_comment_authors",
        "m5_audit_access_checks_expired_leases_and_out_of_range_points",
        "m5_audit_ctrl_enter_rich_checks_implicit_format_and_auto_wrap_separately",
        "m5_audit_ctrl_enter_rich_rejects_partial_array_before_writes",
        "m5_audit_dropped_peer_flush_marker_reports_disconnect",
        "m5_audit_exit_budget_includes_unsent_outbox_chunks",
        "m5_audit_external_paste_checks_old_rich_runs_and_undo",
        "m5_audit_fill_checks_format_permission_before_any_writes",
        "m5_audit_fill_options_cannot_restore_newly_hidden_rows",
        "m5_audit_generic_cell_batch_cannot_skip_permissions",
        "m5_audit_group_clear_checks_every_sheet_and_restores_sparse_rich_cells",
        "m5_audit_guest_rejection_does_not_cancel_later_valid_batches",
        "m5_audit_guest_style_only_exit_waits_for_host_rejection",
        "m5_audit_partial_array_rejected_across_point_rect_and_source_clear",
        "m5_audit_prepared_edits_reject_coordinate_drift_and_missing_history",
        "m5_audit_reconnect_recovers_unsent_style_merge_and_meta_once",
        "m5_audit_rejected_sheet_meta_never_reports_delivered",
        "m5_audit_rejoin_deduplicates_then_restores_lamport_order",
        "m5_audit_remote_axis_move_preserves_pending_guest_input",
        "m5_audit_remote_delete_drops_removed_cells_and_rewrites_cross_sheet_references",
        "m5_audit_remote_insert_rebases_unsubmitted_guest_tail_once",
        "m5_audit_remote_partial_shift_archives_only_intersecting_guest_inputs",
        "m5_audit_replace_numeric_equivalent_is_a_strict_noop",
        "m5_audit_replace_preserves_dynamic_anchor_history_across_thresholds",
        "m5_audit_replace_then_insert_preserves_queued_tail",
        "m5_audit_smart_fill_and_drag_copy_keep_rich_history_and_permissions",
        "m5_audit_smart_fill_and_options_ignore_spill_cache_as_input",
        "m5_audit_style_change_during_replace_keeps_spill_redo_replayable",
        "m5_audit_wps_badge_restores_authored_input_instead_of_spill_cache",
        "m5_audit_wps_blank_value_paste_preserves_spill_without_history",
        "m5_audit_wps_directional_fill_preserves_spill_tails",
        "m5_audit_wps_format_only_accepts_locked_anchor_without_unlocking_it",
        "m5_audit_wps_pasting_identical_values_keeps_clean_revision",
        "m5_audit_wps_width_and_cells_share_one_history_entry",
        "m5_audit_new_comment_cannot_overtake_pending_note_metadata",
        "flash_result_tests::m6_flash_ambiguous_amounts_preview_choice_cancel_and_stale",
        "flash_result_tests::m6_flash_validation_batch_accept_inspect_cancel_and_stop",
        "flash_result_tests::m6_flash_navigate_select_and_retry_only_unmatched",
        "flash_result_tests::m6_flash_split_choice_keeps_siblings_and_selected_sources",
        "flash_result_tests::m6_flash_cancel_after_validation_before_commit",
        "flash_result_tests::m6_flash_dense_auto_fill_finishes_without_fixed_wait",
        "flash_result_tests::m6_flash_undo_then_fresh_shortcut_fills_every_matching_row",
        "flash_result_tests::m6_flash_completed_auto_repeats_without_job_and_relearns_after_edit",
        "flash_result_tests::m6_flash_small_retry_bounds_results_unmatched_and_history",
        "flash_result_tests::m6_flash_repeat_skips_unchanged_results_but_rechecks_styles_and_ownership",
        "tx_exec::tests::m6_flash_indexed_validation_preserves_priority_and_batch_references",
        "tx_exec::tests::m6_flash_sorted_column_coverage_preserves_array_holes",
        "tx_exec::tests::m6_flash_formats_reuse_only_identical_base_and_number_format",
        "edit_contract_tests::m6_flash_multi_target_range_protection_history_and_roundtrip",
        "edit_contract_tests::m6_flash_multi_target_failure_is_atomic_and_tcp_replays_as_one",
        "flash_ghost::tests::m6_flash_ghost_opt_in_enter_undo_and_persist",
        "flash_ghost::tests::m6_flash_ghost_escape_ime_edit_and_stale_selection",
        "flash_ghost::tests::m6_flash_ghost_refuses_invalid_or_oversized_ranges",
        "flash_ghost::tests::m6_flash_unmatched_markers_follow_frozen_view_and_dismiss",
        "flash_result_tests::m6_flash_badge_switch_pattern_and_undo",
        "flash_result_tests::m6_flash_badge_locate_unmatched_without_mutation",
        "flash_result_tests::m6_flash_badge_cancel_pending_job_without_mutation",
        "edit_contract_tests::m6_flash_fill_ribbon_shortcut_dialog_protection_history_and_roundtrip",
        "edit_contract_tests::m6_flash_fill_source_totals_preference_and_target_formulas",
        "edit_contract_tests::m6_flash_fill_tcp_lock_commit_undo_redo",
        "edit_contract_tests::m6_flash_fill_refinement_respects_bounds_formulas_and_disjoint_ranges",
        "edit_contract_tests::m6_flash_fill_format_denial_preserves_palette_and_formula",
        "edit_contract_tests::m6_flash_fill_async_boundaries_cancel_and_recheck_before_commit",
        "edit_contract_tests::m6_flash_fill_validation_and_replacing_original_example_are_atomic",
        "edit_contract_tests::m6_flash_fill_noop_retry_keeps_original_undo_boundary",
        "wps_regression_tests::wps_ctrl_e_edit_commit_formatted_dates_numeric_and_refinement",
        "wps_tools::drag_flash::tests::drag_flash_switch_preserves_original_inputs_filter_styles_and_history",
        "wps_tools::drag_flash::tests::drag_flash_rejects_failed_inference_stale_targets_and_locks_atomically",
        "m6_contract_case_expansion_respects_utf16_limit",
        "m6_contract_dependent_formula_at_recalc_boundary",
        "m6_contract_invalid_parameters_and_late_overflow_leave_no_partial_commit",
        "m6_contract_large_history_at_batch_boundary",
        "m6_contract_overlap_history_and_noop_preserve_redo",
        "m6_contract_partial_array_and_pivot_content_guards_are_atomic",
        "m6_contract_preserves_rich_text_formulas_spill_ownership_and_style_only_tails",
        "m6_contract_protection_distinguishes_contents_from_number_formats",
        "m6_contract_real_tcp_lock_then_commit_undo_and_redo",
        "m6_contract_roundtrip_xlsx_and_biff8",
        "m6_contract_skip_filtered_rows_but_include_manually_hidden_rows",
        "m6_contract_tcp_cell_budget_and_style_chunks_at_boundaries",
        "m6_guard_app_incremental_admission",
        "m6_guard_rejects_raw_access_and_side_effects",
        "m6_guard_rejects_relocated_writes_and_relaxed_caps",
        "m6_guard_selection_edit_boundary",
        "m6_ribbon_selection_edits_dispatch_all_five_commands_on_multiple_ranges",
        "m6_selection_dialog_enter_and_escape_stay_out_of_grid",
        "m6_selection_dialog_rejects_invalid_parameters_and_target_changes",
        "m6_contract_inherited_style_partial_conflicts_do_not_reenter_history",
        "m6_contract_undo_restores_inherited_styles_and_preserves_equal_explicit_pins",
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
        "m55_threshold_sync_async_recalc_and_style_chunk_t_minus_1_t_t_plus_1",
        "biff8_seamless_autosave_works_for_single_user_host_active_and_parked_tabs_and_blocks_unsafe_docs",
        "biff8_autosave_format_ceiling_pauses_without_spinning_preserves_dirty_and_resumes_on_edit",
        "biff8_shared_drive_delta_sync_and_failover_after_single_and_double_host_save",
        "biff8_shared_drive_parked_tab_host_save_and_parked_peer_failover",
        "biff8_shared_drive_failover_after_prejoin_row_ops_over_delta_and_full_snapshot_and_undo",
        "biff8_shared_drive_failover_save_then_unsaved_row_op_and_watermark_race",
        "biff8_bottom_pinned_cf_formula_multisave_and_rich_structural_host_receipt_coverage",
        "security_zero_fs_worker_parent_os_calls_heartbeats_junctions_and_unmounted_probes",
        "warm_sandbox_session_persistence_error_recovery_timeouts_cancel_and_zero_orphans",
        "wb_insert_images_parallel_batch_order_fits_limits_xlsx_roundtrip_and_undo",
        "merged_cell_multi_select_drag_shift_ctrl_and_arrow_include_last_merge",
        "frozen_pane_selection_tint_and_border_render_above_frozen_bg_including_with_merges_and_scroll",
        "full_columns_copy_and_paste_succeed_with_straddling_and_contained_merges",
        "wps_shapes_all_52_insert_change_style_undo_redo_and_xlsx_roundtrip",
        "wps_shapes_zoom_frozen_coords_draw_mode_and_esc_cancel",
        "wps_shapes_multiselect_align_zorder_clipboard_nudge_inline_edit_and_studio",
        "wps_shapes_protection_denial_and_allow_objects_leave_zero_residue",
        "textbox_screen_rect_roundtrips_at_zoom_and_frozen_panes",
        "wps_grid_filter_value_topn_date_period_invert_only_and_roundtrip",
        "wps_more_sort_dialog_manual_reorder_value_calc_sort_custom_list_and_roundtrip",
        "pivot_collab_enhanced_filter_and_more_sort_sync_to_peer_and_undo",
        "pivot_sidebar_reliably_reopens_on_click_after_dismiss_slot_displacement_chart_edit_and_external",
        "biff8_legacy_overlay_replays_each_structural_row_op_once",
        "biff8_room_baseline_and_pending_formulas_pin_the_source_grid",
        "quick_sort_ignores_uncommitted_filter_drafts",
        "more_sort_rejects_stale_fields_and_custom_lists",
        "compact_grid_filter_switches_fields_from_the_header_and_cancels_sort",
        "format_cells_mixed_pattern_edits_preserve_untouched_dimensions",
        "format_cells_imported_pattern_colors_survive_independent_edits",
        "format_cells_wps_enhanced_all_six_tabs_roundtrip_and_undo",
        "general_long_decimal_auto_rounds_without_hashes_and_col_divider_dblclick_autofits",
        "pivot_chart_slicer_filter_excludes_totals_preserves_series_style_and_supports_empty_sheet_source",
        "pivot_chart_commands_resolve_bound_report_and_reject_stale_targets",
        "merged_full_columns_keep_inherited_and_cleared_formats_through_undo_and_reopen",
        "merged_full_columns_reconcile_row_defaults_and_check_explicit_clear_permission",
        "merged_full_columns_whole_sheet_keeps_sparse_axes_and_cross_book_patterns",
        "interaction_contract_reverse_merge_goto_blanks_fill_and_no_match",
        "goto_blanks_respects_rejected_cell_edit",
        "goto_blanks_keeps_finite_ranges_near_sheet_edges",
        "goto_blanks_11738_col_semantics_edge_cases_and_partial_column_clip",
        "ai_composer_menu_owns_enter_tab_and_escape_without_sending",
        "ai_composer_ime_commit_enter_does_not_prematurely_send",
        "pivot_hide_last_member_rejection_preserves_model_and_history",
        "pivot_manual_move_preserves_hidden_slots_and_dialog_order",
        "pivot_first_manual_move_preserves_hidden_ranks_on_both_axes",
        "status_bar_ready_context_refreshes_selection_with_all_stats_disabled",
        "format_dialog_bounds_keep_six_tabs_and_special_lists_usable",
        "format_dialog_footer_stays_visible_on_short_and_scaled_screens",
        "format_dialog_ctrl_selection_mixed_wrap_first_click_and_undo",
        "format_dialog_mixed_styles_cover_fragmented_and_whole_axis_selections",
        "ai_composer_must_share_text_edit_input_guards",
        "interaction_contract_dirty_sheet_merge_freeze_and_whole_col_copy",
        "interaction_contract_dirty_sheet_zoom_divider_autofit_and_general_display",
        "interaction_contract_row_divider_double_click_autofits_squeezed_wrapped_and_multiselect",
        "interaction_contract_dirty_sheet_focus_ribbon_sidebar_roundtrip",
        "interaction_contract_chart_source_follows_document_sheet_and_chart_identity",
        "interaction_contract_chart_source_rejects_missing_sheet_and_applies_valid_range",
        "interaction_contract_delete_sheet_clears_same_index_chart_focus_and_sidebar",
        "canvas_drafts_follow_sheet_moves_and_are_discarded_on_last_tab_delete",
        "shape_ribbon_capabilities_gate_all_variants_and_mixed_selection",
        "shape_ribbon_palette_tracks_selection_and_hides_unsupported_no_outline",
        "interaction_contract_dirty_sheet_ui_kit_textedit_ime_and_context_menu",
        "interaction_contract_dirty_sheet_capability_to_render_no_dead_controls",
        "interaction_contract_fragmented_selection_render_stats_menu_and_fill_budget",
        "unified_canvas_focus_and_right_sidebar_slot_state_machine_contract",
        "closing_tab_with_studio_pending_undo_does_not_contaminate_new_blank_workbook",
        "singleline_and_multiline_inputs_guard_ime_enter_and_expose_context_menu",
        "modal_window_text_input_ime_enter_does_not_blur_or_trigger_primary_button",
        "bare_text_edit_must_use_ui_kit",
        "legacy_scattered_focus_and_sidebar_fields_must_not_reappear")
    # Preserve individual assertions, even if an unrelated test was added in
    # the same commit. Check the tests actually executed, not the filter count.
    if ($env:CELLAN_ARCH_DIFF_BASE) {
        if ($env:CELLAN_ARCH_DIFF_BASE -notmatch '^[0-9a-f]{40}$') { throw "Invalid admission base" }
        $previous = (& git show "${env:CELLAN_ARCH_DIFF_BASE}:scripts/test-data-integrity.ps1") -join "`n"
        if ($LASTEXITCODE) { throw "Cannot load required tests from the admission base" }
        $names = [regex]::Matches($previous, '(?m)^\s*"([a-zA-Z0-9_]+)"[,)]')
        if ($names.Count -lt 186) { throw "Incomplete M5 regression inventory" }
        foreach ($test in $names) {
            $name = $test.Groups[1].Value
            if (!$verifiedNames.Contains($name)) { throw "Required regression removed: $name" }
        }
    }
    Write-Host "[gate] All required data integrity regressions passed ($($verifiedNames.Count) unique names)."
} finally {
    foreach ($key in $prior.Keys) {
        [Environment]::SetEnvironmentVariable($key, $prior[$key], "Process")
    }
    if ((Split-Path -Parent ([IO.Path]::GetFullPath($runDir))) -eq $targetRoot -and (Test-Path -LiteralPath $runDir)) {
        Remove-Item -LiteralPath $runDir -Recurse -Force
    }
    Pop-Location
}
