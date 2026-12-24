//! Rust implementation of NDR's services and compatibility behavior.
pub mod archive;
pub mod audio_preview;
pub mod cache;
pub mod command_line;
pub mod commands;
pub mod compat;
pub mod disk;
pub mod file_dialogs;
pub mod folder_cache;
pub mod folder_compare;
pub mod folder_index;
pub mod folder_journal;
pub mod folder_snapshot;
pub mod folder_tree;
pub mod fsops;
pub mod lifecycle;
pub mod list_export;
pub mod listing;
mod listing_budget;
pub mod listing_cache;
pub mod markup;
pub mod msgbox;
pub mod names;
pub mod native;
mod operation_control;
mod operation_diagnostic;
pub mod parity;
pub mod path_identity;
pub mod remote;
pub mod rename_macros;
pub mod settings;
pub mod shell_menu;
pub mod shell_tree;
pub mod shortcut_bindings;
pub mod shortcut_editor;
pub mod split;
pub mod styles;
pub mod tools;
pub mod update;
pub mod vault;
#[cfg(windows)]
mod wsl_delete;
#[cfg(windows)]
mod wsl_path;
#[cfg(windows)]
mod wsl_trash;
