//! `lightgo-mcp`: MCP server over stdio. See the library docs (`apps/mcp/src/lib.rs`)
//! and `docs/learn/10-mcp-and-remote-control.md`.
//!
//! ```text
//! cargo run -q --release -p mcp            # what .mcp.json runs
//! ```
//!
//! Environment: `LIGHTGO_REMOTE_PORT` (default 27016), `LIGHTGO_REMOTE_TOKEN`,
//! `LIGHTGO_PROJECT_ROOT` (default: current directory), `LIGHTGO_MCP_ALLOW` (scene
//! folders, default `assets,scenes`), `RUST_LOG` (logs go to stderr).

use std::io::{BufReader, stdin, stdout};

use mcp::{McpServer, ServerConfig, serve};

fn main() {
    // env_logger writes to stderr, which MCP clients show as server logs. stdout carries
    // only protocol messages: a stray println! here would corrupt the stream.
    lg_core::log_init::init();
    let mut server = McpServer::new(ServerConfig::from_env());
    let input = BufReader::new(stdin().lock());
    if let Err(e) = serve(input, stdout().lock(), &mut server) {
        log::error!("stdio failed: {e}");
        std::process::exit(1);
    }
}
