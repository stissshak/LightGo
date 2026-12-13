//! A headless LightGo app hosting the remote control endpoint: the live target for the
//! MCP server without a GPU or a window.
//!
//! ```text
//! cargo run -p lg_remote --example headless_host            # 127.0.0.1:27016, runs until Ctrl+C
//! cargo run -p lg_remote --example headless_host -- --port 27100 --secs 60
//! LIGHTGO_REMOTE_TOKEN=secret cargo run -p lg_remote --example headless_host
//! ```
//!
//! Then, in another terminal, talk to it directly (one JSON request per line):
//!
//! ```text
//! nc 127.0.0.1 27016
//! {"id": 1, "method": "status"}
//! {"id": 2, "method": "execute", "params": {"command": {"op": "list_entities"}}}
//! ```
//!
//! or through the MCP server: `cargo run -p mcp` (it connects automatically).
//!
//! The whole integration is: start the endpoint, call `pump` once per frame. See
//! `lg_remote::demo` for the hooks (status, pause/play/step, screenshot).

use std::time::{Duration, Instant};

use lg_remote::demo::{DemoHost, demo_app, run_loop};
use lg_remote::{RemoteConfig, RemoteEndpoint};

fn main() {
    lg_core::log_init::init();
    let mut config = RemoteConfig::from_env("headless_host");
    let mut secs: Option<u64> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                config.port = args
                    .next()
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(config.port)
            }
            "--secs" => secs = args.next().and_then(|s| s.parse().ok()),
            other => {
                eprintln!("unknown argument {other}; usage: headless_host [--port N] [--secs N]");
                std::process::exit(2);
            }
        }
    }
    let mut endpoint = match RemoteEndpoint::start(config) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("cannot start the endpoint: {e} (is another app using the port? try --port)");
            std::process::exit(1);
        }
    };
    let mut app = demo_app(64);
    let mut host = DemoHost::default();
    log::info!(
        "headless host: 64 Hz simulation, endpoint on {}",
        endpoint.local_addr()
    );
    let start = Instant::now();
    run_loop(&mut app, &mut endpoint, &mut host, 120, || {
        secs.is_some_and(|s| start.elapsed() >= Duration::from_secs(s))
    });
    log::info!("headless host: done at tick {}", app.current_tick().0);
}
