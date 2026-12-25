//! Consolidated sheetcore integration test hub: core_pivot.
//!
//! Registered in crates/core/Cargo.toml (utotests = false) to avoid linking 248 separate test binaries.

#[path = "external_pivot.rs"]
mod external_pivot;
#[path = "perf_pivot_budget_tests.rs"]
mod perf_pivot_budget_tests;
#[path = "pivot_accuracy.rs"]
mod pivot_accuracy;
#[path = "pivot_analysis.rs"]
mod pivot_analysis;
#[path = "pivot_attachments.rs"]
mod pivot_attachments;
#[path = "pivot_chart_fidelity.rs"]
mod pivot_chart_fidelity;
#[path = "pivot_file.rs"]
mod pivot_file;
#[path = "pivot_filter_conditions.rs"]
mod pivot_filter_conditions;
#[path = "pivot_multi_parts.rs"]
mod pivot_multi_parts;
#[path = "pivot_real.rs"]
mod pivot_real;
#[path = "pivot_report_design.rs"]
mod pivot_report_design;
#[path = "pivot_save_lifecycle.rs"]
mod pivot_save_lifecycle;
#[path = "pivot_structure.rs"]
mod pivot_structure;
#[path = "ocr_pivot_core_fixes.rs"]
mod ocr_pivot_core_fixes;
#[path = "pivot_wps_layout.rs"]
mod pivot_wps_layout;
