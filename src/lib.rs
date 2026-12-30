pub mod changes;
pub mod cli;
pub(crate) mod clock;
pub mod config;
pub mod daemon;
pub mod db;
pub mod doctor;
pub mod error;
pub mod escape;
pub(crate) mod fsutil;
pub mod impact;
pub mod ingest;
pub mod mcp;
pub mod pack;
pub(crate) mod programs;
pub mod serve;
pub mod setup;
pub(crate) mod shutdown;
pub mod skill;
pub mod sources;
#[cfg(test)]
pub(crate) mod testing;
pub mod ui;
pub mod update;
pub mod verify;
#[cfg(windows)]
mod windows;

use std::io::IsTerminal;

use tracing_subscriber::EnvFilter;

/// The plural ending of a noun counted `count` times.
pub(crate) fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Initialize structured tracing strictly on `stderr` so `stdout` remains clean for MCP `stdio`.
pub fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_tracing_is_idempotent() {
        init_tracing();
        init_tracing();
    }
}
