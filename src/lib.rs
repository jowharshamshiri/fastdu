//! fastdu: a disk usage analyzer with an interactive terminal browser.

pub mod app;
pub mod build;
pub mod build_info;
pub mod cache;
pub mod cli;
pub mod delete;
pub mod errors;
pub mod export;
pub mod format;
pub mod job;
pub mod model;
pub mod scan;
pub mod sys;
pub mod ui;
pub mod verify;
pub mod watch;
pub mod worker;

// The rules build.rs stamps `--build-info` by, held by their tests here.
#[cfg(test)]
#[path = "../build/stamp.rs"]
mod stamp;
