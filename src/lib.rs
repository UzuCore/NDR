//! Rust implementation of NDR's services and compatibility behavior.
pub mod settings;
pub mod cache;
pub mod folder_cache;
pub mod compat;
pub mod fsops;
#[cfg(windows)]
mod wsl_delete;
#[cfg(windows)]
mod wsl_path;
#[cfg(windows)]
mod wsl_trash;
mod operation_diagnostic;
pub mod native;
pub mod remote;
pub mod tools;
pub mod archive;
pub mod disk;
pub mod shell_menu;
pub mod shell_tree;
pub mod styles;
pub mod lifecycle;
pub mod commands;
pub mod msgbox;
pub mod names;
pub mod parity;
pub mod rename_macros;
pub mod shortcut_editor;
pub mod split;
pub mod update;
pub mod vault;
pub mod file_dialogs;
pub mod folder_compare;
pub mod folder_tree;
pub mod folder_index;
pub mod folder_journal;
pub mod folder_snapshot;
pub mod command_line;
pub mod list_export;
pub mod listing;
mod listing_budget;
pub mod listing_cache;
pub mod markup;
pub mod shortcut_bindings;
