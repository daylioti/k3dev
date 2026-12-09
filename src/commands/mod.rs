//! Command module
//!
//! This module provides typed command identifiers and command execution utilities.

mod cluster_source;
mod executor;
mod info_exec;
mod types;
mod visibility;

pub use cluster_source::{watch_cluster_commands, ClusterCommands};
pub use executor::CommandContext;
pub use info_exec::{capture_exec, strip_ansi, trim_output};
pub use types::PaletteCommandId;
pub use visibility::check_visible;
