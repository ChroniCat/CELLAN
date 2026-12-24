//! Consolidated sheetcore integration test hub: core_office_compat.
//!
//! Registered in crates/core/Cargo.toml (utotests = false) to avoid linking 248 separate test binaries.

#[path = "biff8_mixed_office_export.rs"]
mod biff8_mixed_office_export;
#[path = "document_resign.rs"]
mod document_resign;
#[path = "native_office_formats.rs"]
mod native_office_formats;
#[path = "native_private_parts.rs"]
mod native_private_parts;
#[path = "ocr_media_collab_fixes.rs"]
mod ocr_media_collab_fixes;
#[path = "perf_xls_office.rs"]
mod perf_xls_office;
