//! Consolidated sheetcore integration test hub: core_features.
//!
//! Registered in crates/core/Cargo.toml (utotests = false) to avoid linking 248 separate test binaries.

#[path = "audit_regression_fixes.rs"]
mod audit_regression_fixes;
#[path = "audit_style_text.rs"]
mod audit_style_text;
#[path = "autofit_width.rs"]
mod autofit_width;
#[path = "c07_dv_dynamic.rs"]
mod c07_dv_dynamic;
#[path = "c07_dv_offset.rs"]
mod c07_dv_offset;
#[path = "c07_dv_refs.rs"]
mod c07_dv_refs;
#[path = "c07_dv_style.rs"]
mod c07_dv_style;
#[path = "c12_multi.rs"]
mod c12_multi;
#[path = "c12_sort_order.rs"]
mod c12_sort_order;
#[path = "c17_cf_priority.rs"]
mod c17_cf_priority;
#[path = "c17_dxf_borders.rs"]
mod c17_dxf_borders;
#[path = "c17_dxf_fill.rs"]
mod c17_dxf_fill;
#[path = "c18_pattern.rs"]
mod c18_pattern;
#[path = "c18_theme.rs"]
mod c18_theme;
#[path = "c18_unknown.rs"]
mod c18_unknown;
#[path = "c19_advanced.rs"]
mod c19_advanced;
#[path = "c19_axes.rs"]
mod c19_axes;
#[path = "c19_combo.rs"]
mod c19_combo;
#[path = "c19_labels.rs"]
mod c19_labels;
#[path = "c19_radar.rs"]
mod c19_radar;
#[path = "c19_refresh.rs"]
mod c19_refresh;
#[path = "c19_secondary.rs"]
mod c19_secondary;
#[path = "c20_stroke.rs"]
mod c20_stroke;
#[path = "chart_insert.rs"]
mod chart_insert;
#[path = "chart_kinds.rs"]
mod chart_kinds;
#[path = "chart_studio.rs"]
mod chart_studio;
#[path = "chart_style.rs"]
mod chart_style;
#[path = "comments.rs"]
mod comments;
#[path = "conditional_format.rs"]
mod conditional_format;
#[path = "data_validation.rs"]
mod data_validation;
#[path = "excel_multiselect.rs"]
mod excel_multiselect;
#[path = "excel_multiselect_export.rs"]
mod excel_multiselect_export;
#[path = "font_style.rs"]
mod font_style;
#[path = "format_edit.rs"]
mod format_edit;
#[path = "freeze.rs"]
mod freeze;
#[path = "gap3_cf.rs"]
mod gap3_cf;
#[path = "gap4_data_tools.rs"]
mod gap4_data_tools;
#[path = "gap5_format_typography.rs"]
mod gap5_format_typography;
#[path = "gap6_formula_engine.rs"]
mod gap6_formula_engine;
#[path = "multi_table_filters.rs"]
mod multi_table_filters;
#[path = "multiselect_portable.rs"]
mod multiselect_portable;
#[path = "ocr_chart_roundtrip_fixes.rs"]
mod ocr_chart_roundtrip_fixes;
#[path = "ocr_style_parse_currency_fixes.rs"]
mod ocr_style_parse_currency_fixes;
#[path = "p0_bleeding_fixes.rs"]
mod p0_bleeding_fixes;
#[path = "qa01_shapes_edit.rs"]
mod qa01_shapes_edit;
#[path = "release_192_fixes.rs"]
mod release_192_fixes;
#[path = "review_183_fixes.rs"]
mod review_183_fixes;
#[path = "search_matches.rs"]
mod search_matches;
#[path = "sort_filter.rs"]
mod sort_filter;
#[path = "sort_formula_relocation.rs"]
mod sort_formula_relocation;
#[path = "sparklines.rs"]
mod sparklines;
#[path = "style_merge.rs"]
mod style_merge;
#[path = "table_calculated.rs"]
mod table_calculated;
#[path = "table_object.rs"]
mod table_object;
#[path = "text_unicode_matching.rs"]
mod text_unicode_matching;
#[path = "textbox.rs"]
mod textbox;
#[path = "ui15_fixture.rs"]
mod ui15_fixture;
#[path = "ui15_style.rs"]
mod ui15_style;
#[path = "ui20_pictures.rs"]
mod ui20_pictures;
#[path = "ui28_names.rs"]
mod ui28_names;
#[path = "v180_review_fixes.rs"]
mod v180_review_fixes;
#[path = "v181_review_fixes.rs"]
mod v181_review_fixes;
#[path = "image_formula_forms.rs"]
mod image_formula_forms;
#[path = "windows_text_positions.rs"]
mod windows_text_positions;
#[path = "workbench_review.rs"]
mod workbench_review;
#[path = "wps_data_tools.rs"]
mod wps_data_tools;
#[path = "wps_picture_aspect_fixes.rs"]
mod wps_picture_aspect_fixes;
