//! `fpostctl`: deploy and operate a Featherpost server with Docker Compose.

// First, so that `t!` is in scope in every module below.
#[macro_use]
pub mod i18n;

pub mod address;
pub mod caddy;
pub mod cli;
pub mod cli_help;
pub mod commands;
pub mod dir;
pub mod dns;
pub mod docker;
pub mod envfile;
pub mod error;
mod files;
pub mod health;
pub mod release;
pub mod runner;
pub mod shown;
pub mod snapshot;
pub mod state;
pub mod templates;
pub mod types;
pub mod ui;

/// The version of the crate and of the `fpostctl` binary.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
