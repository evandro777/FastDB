//! UI-independent logic: settings, the database drivers, statement splitting, edits, CSV and the SQL editor's text
//! engine (buffer, wrap, highlight; copied from FastEdit). Keep Slint out of this crate so a CLI can reuse it.
pub mod buffer;
pub mod completion;
pub mod csv;
pub mod db;
pub mod editor;
pub mod files;
pub mod highlight;
pub mod secrets;
pub mod settings;
pub mod sql;
pub mod wrap;
