//! Consolidated sheetcore integration test hub: core_tx_sync.
//!
//! Registered in crates/core/Cargo.toml (utotests = false) to avoid linking 248 separate test binaries.

#[path = "band_row_delete.rs"]
mod band_row_delete;
#[path = "band_row_delete_room.rs"]
mod band_row_delete_room;
#[path = "c14_guard.rs"]
mod c14_guard;
#[path = "c15_protection.rs"]
mod c15_protection;
#[path = "callback_bindings.rs"]
mod callback_bindings;
#[path = "cell_shift_preflight.rs"]
mod cell_shift_preflight;
#[path = "coord_transform.rs"]
mod coord_transform;
#[path = "date_system.rs"]
mod date_system;
#[path = "date_system_shared.rs"]
mod date_system_shared;
#[path = "edit_lock.rs"]
mod edit_lock;
#[path = "error_wire_undo.rs"]
mod error_wire_undo;
#[path = "gap7_collab_sheets_views.rs"]
mod gap7_collab_sheets_views;
#[path = "gap8_clipboard_fill_undo.rs"]
mod gap8_clipboard_fill_undo;
#[path = "gap9_editing_input_assist.rs"]
mod gap9_editing_input_assist;
#[path = "layout_state_machine.rs"]
mod layout_state_machine;
#[path = "m4_cross_invariants.rs"]
mod m4_cross_invariants;
#[path = "m41_integrity.rs"]
mod m41_integrity;
#[path = "m5_input_semantics.rs"]
mod m5_input_semantics;
#[path = "move_blocks.rs"]
mod move_blocks;
#[path = "ocr_canvas_cross_track_glue.rs"]
mod ocr_canvas_cross_track_glue;
#[path = "ocr_canvas_refs_fixes.rs"]
mod ocr_canvas_refs_fixes;
#[path = "peer_delivery_state_machine.rs"]
mod peer_delivery_state_machine;
#[path = "phase5_core.rs"]
mod phase5_core;
#[path = "postfix_structural_bindings.rs"]
mod postfix_structural_bindings;
#[path = "refs_copy.rs"]
mod refs_copy;
#[path = "refs_structural.rs"]
mod refs_structural;
#[path = "room_cell_shift.rs"]
mod room_cell_shift;
#[path = "room_transaction_state_machine.rs"]
mod room_transaction_state_machine;
#[path = "sheet_cow_axis_styles.rs"]
mod sheet_cow_axis_styles;
#[path = "sheet_hidden.rs"]
mod sheet_hidden;
#[path = "sheet_operations.rs"]
mod sheet_operations;
#[path = "structural_edit.rs"]
mod structural_edit;
#[path = "tx_invariants.rs"]
mod tx_invariants;
#[path = "undo_scope.rs"]
mod undo_scope;
#[path = "undo_structure.rs"]
mod undo_structure;
#[path = "workbook_tx.rs"]
mod workbook_tx;
