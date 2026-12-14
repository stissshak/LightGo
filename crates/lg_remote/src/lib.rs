//! LightGo remote control: let local tools drive a *running* app.
//!
//! The Command API (`lg_command`) edits a `World` given JSON. This crate puts that API
//! (plus a few app-level hooks) behind a small local network endpoint, so a separate
//! process (the MCP server that an LLM talks to, a test, a script) can inspect and edit
//! the live game while it runs:
//!
//! ```text
//!  LLM ──MCP/stdio──> lightgo-mcp ──TCP 127.0.0.1:27016──> RemoteEndpoint (in the app)
//!                     (RemoteClient)    newline JSON           │ pump(&mut world) per frame
//!                                                              ▼
//!                                                   History::execute_value -> World
//! ```
//!
//! - [`RemoteEndpoint`]: hosted by the app. Networking on helper threads; the World is
//!   only touched in [`RemoteEndpoint::pump`], called once per frame by the app.
//! - [`RemoteHost`]: hooks the app implements (status, screenshot, play/pause/step/stop, and
//!   the command gates `check_command` / `validate_world`); all optional. The game
//!   client's hooks (`crates/lg_client/src/remote.rs`) are the full-size example.
//! - [`RemoteClient`]: the blocking client tools use.
//! - [`protocol`]: the wire format; [`base64`] for PNG bytes inside JSON.
//! - [`demo`]: a headless reference host (tests, the `headless_host` example).
//!
//! Hosting it in an app is three lines: see the `headless_host` example and
//! `docs/learn/10-mcp-and-remote-control.md`.

pub mod base64;
mod client;
pub mod demo;
mod endpoint;
pub mod protocol;

pub use client::{ClientError, RemoteClient};
pub use endpoint::{NoHooks, RemoteConfig, RemoteEndpoint, RemoteHost, Responder};
pub use protocol::{DEFAULT_PORT, PORT_ENV, RemoteError, TOKEN_ENV};
