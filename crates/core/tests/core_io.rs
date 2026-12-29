//! Consolidated sheetcore integration test hub: core_io.
//!
//! Registered in crates/core/Cargo.toml (utotests = false) to avoid linking 248 separate test binaries.

#[path = "add_sheet_save.rs"]
mod add_sheet_save;
#[path = "audit_io_tables.rs"]
mod audit_io_tables;
#[path = "backup_order.rs"]
mod backup_order;
#[path = "c11_compat.rs"]
mod c11_compat;
#[path = "c16_objects.rs"]
mod c16_objects;
#[path = "c16_pdf_bold.rs"]
mod c16_pdf_bold;
#[path = "c16_pic_anchor.rs"]
mod c16_pic_anchor;
#[path = "c16_print.rs"]
mod c16_print;
#[path = "c16_print_hidden.rs"]
mod c16_print_hidden;
#[path = "c21_parts.rs"]
mod c21_parts;
#[path = "csv_import.rs"]
mod csv_import;
#[path = "custom_props.rs"]
mod custom_props;
#[path = "docx_batch_deps.rs"]
mod docx_batch_deps;
#[path = "docx_style_extra.rs"]
mod docx_style_extra;
#[path = "error_persistence.rs"]
mod error_persistence;
#[path = "external_data.rs"]
mod external_data;
#[path = "internal_refresh_core.rs"]
mod internal_refresh_core;
#[path = "internal_refresh_matrix.rs"]
mod internal_refresh_matrix;
#[path = "external_links.rs"]
mod external_links;
#[path = "format_audit_roundtrip.rs"]
mod format_audit_roundtrip;
#[path = "format_contracts.rs"]
mod format_contracts;
#[path = "gap10_objects_io_commands.rs"]
mod gap10_objects_io_commands;
#[path = "layout_default_zero_height_fixes.rs"]
mod layout_default_zero_height_fixes;
#[path = "load_diag.rs"]
mod load_diag;
#[path = "ocr_canvas_rereview.rs"]
mod ocr_canvas_rereview;
#[path = "ocr_shapes_media_roundtrip_fixes.rs"]
mod ocr_shapes_media_roundtrip_fixes;
#[path = "page_setup.rs"]
mod page_setup;
#[path = "password_files.rs"]
mod password_files;
#[path = "pdf_export.rs"]
mod pdf_export;
#[path = "perf_03_fixes_regression.rs"]
mod perf_03_fixes_regression;
#[path = "package_relationships.rs"]
mod package_relationships;
#[path = "perf_core_io_budget_tests.rs"]
mod perf_core_io_budget_tests;
#[path = "perf_cross_layer_integration.rs"]
mod perf_cross_layer_integration;
#[path = "perf_io_probe.rs"]
mod perf_io_probe;
#[path = "persistence_structure.rs"]
mod persistence_structure;
#[path = "print_pagination.rs"]
mod print_pagination;
#[path = "print_render_engine.rs"]
mod print_render_engine;
#[path = "qa01_extended.rs"]
mod qa01_extended;
#[path = "qa01_formats.rs"]
mod qa01_formats;
#[path = "qa01_media_roundtrip.rs"]
mod qa01_media_roundtrip;
#[path = "roundtrip_features.rs"]
mod roundtrip_features;
#[path = "save_replay.rs"]
mod save_replay;
#[path = "save_review_2173.rs"]
mod save_review_2173;
#[path = "save_roundtrip.rs"]
mod save_roundtrip;
#[path = "signed_save_as.rs"]
mod signed_save_as;
#[path = "ui143_general_print.rs"]
mod ui143_general_print;
#[path = "vba_real.rs"]
mod vba_real;
#[path = "vba_source.rs"]
mod vba_source;
#[path = "workbook_save_conflicts.rs"]
mod workbook_save_conflicts;
#[path = "xlsx_save_baseline.rs"]
mod xlsx_save_baseline;
#[path = "xml_line_breaks.rs"]
mod xml_line_breaks;
