//! Testable logic shared by the native LARP launcher.
//!
//! The launcher uses LARP's own settings catalogue and mod loader rules.
//! It does not duplicate or override NVIDIA driver profiles.

pub mod config;
pub mod display;
pub mod launch;
pub mod mods;
pub mod modstore;
pub mod settings;

pub use config::{ConsoleModel, DirectStorageOrdering, InputMode, LauncherConfig};
