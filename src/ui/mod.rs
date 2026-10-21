//! The full-screen interface.

pub mod browser;
pub mod dialogs;
pub mod dirlist;
pub mod help;
pub mod listing;
pub mod panel;
pub mod screen;
pub mod term;

use std::time::Duration;

use crate::cli::ReadOnly;
use crate::format::NumberFormat;

/// Settings that affect what the interface shows and allows.
#[derive(Clone, Debug)]
pub struct ViewOptions {
    pub fmt: NumberFormat,
    /// Extended information (`-e`) is available.
    pub extended: bool,
    pub read_only: ReadOnly,
    /// The tree was imported from a file.
    pub imported: bool,
    pub confirm_quit: bool,
    /// Minimum time between screen updates while scanning.
    pub update_delay: Duration,
}
