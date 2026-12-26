//! gannet desktop GUI: a thin client of the local gannet agent.
//!
//! Like the `gannet` CLI it only talks to the agent's local API
//! (`gannet-api`); it never opens files or talks to peers itself. It lists
//! folders of this PC only where the user picks some ([`picker`]), and the
//! one thing it asks the internet is whether there is a newer gannet
//! ([`updates`]).
// Denied, not forbidden: the pin (always on top) calls Windows directly,
// in `pin.rs` alone.
#![deny(unsafe_code)]

pub mod agent_link;
pub mod agent_update;
pub mod args;
pub mod autostart;
pub mod check_dialog;
pub mod checksums_dialog;
pub mod copy_form;
pub mod drafts;
#[cfg(windows)]
pub mod explorer_menu;
pub mod favorites;
pub mod files_dialog;
pub mod files_tree;
pub mod firewall;
pub mod job_detail;
pub mod jobs_view;
pub mod model;
pub mod new_copy;
pub mod one_window;
pub mod palette;
pub mod paste;
pub mod picker;
pub mod pin;
pub mod prefs;
pub mod recent;
pub mod remote_view;
pub mod settings_model;
pub mod settings_view;
pub mod shortcut;
pub mod source_rows;
pub mod speed_graph;
pub mod ui;
pub mod updates;

/// Width of every sheet, in rem so it scales with the interface.
pub const SHEET_WIDTH: f32 = 36.;
