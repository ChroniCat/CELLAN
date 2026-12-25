//! Consolidated sheetcore integration test hub: core_formula.
//!
//! Registered in crates/core/Cargo.toml (utotests = false) to avoid linking 248 separate test binaries.

#[path = "array_formula.rs"]
mod array_formula;
#[path = "array_functions.rs"]
mod array_functions;
#[path = "array_shape.rs"]
mod array_shape;
#[path = "array_structure.rs"]
mod array_structure;
#[path = "audit_arrays_grouped.rs"]
mod audit_arrays_grouped;
#[path = "audit_core_caches.rs"]
mod audit_core_caches;
#[path = "audit_core_funcs.rs"]
mod audit_core_funcs;
#[path = "audit_core_mod.rs"]
mod audit_core_mod;
#[path = "audit_extra_dist.rs"]
mod audit_extra_dist;
#[path = "binomial_inverse_boundaries.rs"]
mod binomial_inverse_boundaries;
#[path = "c05_matrix.rs"]
mod c05_matrix;
#[path = "calc_iteration.rs"]
mod calc_iteration;
#[path = "calc_ux_fixes.rs"]
mod calc_ux_fixes;
#[path = "comparison_semantics.rs"]
mod comparison_semantics;
#[path = "conditional_financial_regressions.rs"]
mod conditional_financial_regressions;
#[path = "crash_hang_guards.rs"]
mod crash_hang_guards;
#[path = "criteria_lookup_parity.rs"]
mod criteria_lookup_parity;
#[path = "displayed_precision_incremental.rs"]
mod displayed_precision_incremental;
#[path = "docx_funcs_crit.rs"]
mod docx_funcs_crit;
#[path = "docx_mod_arrays.rs"]
mod docx_mod_arrays;
#[path = "error_values.rs"]
mod error_values;
#[path = "ets_interval.rs"]
mod ets_interval;
#[path = "ets_timeline_evidence.rs"]
mod ets_timeline_evidence;
#[path = "fncat.rs"]
mod fncat;
#[path = "forecast_ets_native.rs"]
mod forecast_ets_native;
#[path = "formula_aggregate_parity.rs"]
mod formula_aggregate_parity;
#[path = "formula_batch4.rs"]
mod formula_batch4;
#[path = "formula_compatibility_version.rs"]
mod formula_compatibility_version;
#[path = "formula_extra.rs"]
mod formula_extra;
#[path = "formula_parity.rs"]
mod formula_parity;
#[path = "formula_state_machine.rs"]
mod formula_state_machine;
#[path = "formula_strings.rs"]
mod formula_strings;
#[path = "formula_text_coercion.rs"]
mod formula_text_coercion;
#[path = "implicit_intersection.rs"]
mod implicit_intersection;
#[path = "incremental.rs"]
mod incremental;
#[path = "lambda_optional.rs"]
mod lambda_optional;
#[path = "lambda_values.rs"]
mod lambda_values;
#[path = "large_array_function_parity.rs"]
mod large_array_function_parity;
#[path = "let_reference_parity.rs"]
mod let_reference_parity;
#[path = "ocr_formula_accel_fixes.rs"]
mod ocr_formula_accel_fixes;
#[path = "ocr_formula_funcs_fixes.rs"]
mod ocr_formula_funcs_fixes;
#[path = "perf_calc_probe.rs"]
mod perf_calc_probe;
#[path = "perf_text_regex_regressions.rs"]
mod perf_text_regex_regressions;
#[path = "perf_vlookup_recalc_suite.rs"]
mod perf_vlookup_recalc_suite;
#[path = "qa01_min_formula.rs"]
mod qa01_min_formula;
#[path = "qa06_array.rs"]
mod qa06_array;
#[path = "qa06_matrix.rs"]
mod qa06_matrix;
#[path = "recalc_correctness.rs"]
mod recalc_correctness;
#[path = "regex_pcre2.rs"]
mod regex_pcre2;
#[path = "spill_refs.rs"]
mod spill_refs;
#[path = "structured_references.rs"]
mod structured_references;
#[path = "three_d.rs"]
mod three_d;
#[path = "whole_col.rs"]
mod whole_col;
#[path = "whole_row_refs.rs"]
mod whole_row_refs;
#[path = "xlfn_prefixes.rs"]
mod xlfn_prefixes;
#[path = "xlookup_fixes.rs"]
mod xlookup_fixes;
