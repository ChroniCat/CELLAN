//! Consolidated sheetcore integration test hub: core_biff8.
//!
//! Registered in crates/core/Cargo.toml (utotests = false) to avoid linking 248 separate test binaries.

#[path = "biff_formula_state_machine.rs"]
mod biff_formula_state_machine;
#[path = "biff_record_boundaries.rs"]
mod biff_record_boundaries;
#[path = "biff8_advanced.rs"]
mod biff8_advanced;
#[path = "biff8_af_hlink_inplace.rs"]
mod biff8_af_hlink_inplace;
#[path = "biff8_cf12_structural.rs"]
mod biff8_cf12_structural;
#[path = "biff8_cfb_wps_compat.rs"]
mod biff8_cfb_wps_compat;
#[path = "biff8_export_interop.rs"]
mod biff8_export_interop;
#[path = "biff8_incremental_patch.rs"]
mod biff8_incremental_patch;
#[path = "biff8_m0_baseline.rs"]
mod biff8_m0_baseline;
#[path = "biff8_m1_varlen.rs"]
mod biff8_m1_varlen;
#[path = "biff8_m2_objects.rs"]
mod biff8_m2_objects;
#[path = "biff8_m3_structural.rs"]
mod biff8_m3_structural;
#[path = "biff8_m4_release_matrix.rs"]
mod biff8_m4_release_matrix;
#[path = "biff8_note_export.rs"]
mod biff8_note_export;
#[path = "biff8_review_2173.rs"]
mod biff8_review_2173;
#[path = "biff8_rich_export.rs"]
mod biff8_rich_export;
#[path = "biff8_rich_source.rs"]
mod biff8_rich_source;
#[path = "biff8_semantic_roundtrip.rs"]
mod biff8_semantic_roundtrip;
#[path = "biff8_sst_review_fixes.rs"]
mod biff8_sst_review_fixes;
#[path = "biff8_structural_review_fixes.rs"]
mod biff8_structural_review_fixes;
#[path = "biff8_validation.rs"]
mod biff8_validation;
#[path = "binary_boundaries.rs"]
mod binary_boundaries;
#[path = "cfb_differential.rs"]
mod cfb_differential;
#[path = "office_file_compat.rs"]
mod office_file_compat;
#[path = "perf_xls_biff.rs"]
mod perf_xls_biff;
#[path = "perf_xls_pivot_suite.rs"]
mod perf_xls_pivot_suite;
#[path = "save_password_and_biff.rs"]
mod save_password_and_biff;
#[path = "ui152_xls_protect.rs"]
mod ui152_xls_protect;
#[path = "xls_af_read_save_fixes.rs"]
mod xls_af_read_save_fixes;
#[path = "xls_defined_name_scope.rs"]
mod xls_defined_name_scope;
#[path = "xls_excel_acceptance_fixes.rs"]
mod xls_excel_acceptance_fixes;
#[path = "xls_formula_cache.rs"]
mod xls_formula_cache;
#[path = "xls_p0_data_safety.rs"]
mod xls_p0_data_safety;
#[path = "xls_p1_inplace_and_guards.rs"]
mod xls_p1_inplace_and_guards;
#[path = "xls_pagesetup_and_shapes.rs"]
mod xls_pagesetup_and_shapes;
#[path = "xls_pseudo_import.rs"]
mod xls_pseudo_import;
