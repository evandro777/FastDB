//! UI-independent logic: settings, the database drivers, statement splitting, edits and CSV. Keep Slint out of this
//! crate so a CLI can reuse it.
pub mod completion;
pub mod csv;
pub mod db;
pub mod files;
pub mod secrets;
pub mod settings;
pub mod sql;
pub use code_edit::{editor, highlight};
