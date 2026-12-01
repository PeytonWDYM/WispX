//! Portable dictation logic; operating-system integration lives in `platform`.
pub mod app;
pub mod audio;
pub mod history;
pub mod hotkey;
pub mod hotkey_machine;
pub mod listen;
pub mod overlay;
pub mod platform;
pub mod settings;
pub mod stats;
pub mod transcribe;
pub mod ui;
