//! The wire protocol: newline-delimited JSON over loopback TCP.
//!
//! One request or response per line (a JSON text never contains a raw newline: newlines
//! inside strings are escaped as `\n`, so "split on newline" is a complete framing
//! scheme). Requests carry an `id` chosen by the client; the response echoes it, so a
//! client may send several requests without waiting and match the answers.
//!
//! ```text
//! -> {"id": 1, "method": "hello", "params": {"token": "secret"}}
//! <- {"id": 1, "result": {"app": "headless_host", "protocol": 1}}
//! -> {"id": 2, "method": "execute", "params": {"command": {"op": "list_entities"}}}
//! <- {"id": 2, "result": {"result": "entities", "count": 3, "entities": [...]}}
//! -> {"id": 3, "method": "step", "params": {"ticks": 10}}
//! <- {"id": 3, "error": {"kind": "unsupported", "message": "this app does not support step"}}
//! ```
//!
//! It looks like JSON-RPC 2.0 (minus the `"jsonrpc": "2.0"` tag) on purpose: the MCP side
//! speaks JSON-RPC too, and one shape is easier to learn than two. Errors use our
//! `{"kind", "message"}` shape (the Command API's) instead of numeric codes: `kind` is
//! for programs, `message` is written for LLMs.
//!
//! Methods: `hello` (auth + app name), `execute` (a Command), `status`, `screenshot`,
//! `logs`, `play`, `pause`, `step`, `stop`, `editor` (editor UI state: selection, prefab
//! document; only the editor implements it).

use serde_json::{Value, json};

/// Bumped on incompatible protocol changes; reported by `hello`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Default TCP port (the game server uses UDP 27015; this is the next one).
pub const DEFAULT_PORT: u16 = 27016;
/// Environment variable overriding the port (host and tools).
pub const PORT_ENV: &str = "LIGHTGO_REMOTE_PORT";
/// Environment variable with the shared token (host and tools). Unset = no token.
pub const TOKEN_ENV: &str = "LIGHTGO_REMOTE_TOKEN";
/// Longest accepted request line. Big enough for a large scene import, small enough that
/// a broken client cannot make the app allocate gigabytes.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Every method name, for "unknown method" messages.
pub const METHODS: &[&str] = &[
    "hello",
    "execute",
    "status",
    "screenshot",
    "logs",
    "play",
    "pause",
    "step",
    "stop",
    "editor",
];

/// A failed request: machine-readable `kind` plus a message for humans and LLMs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteError {
    pub kind: String,
    pub message: String,
}

impl RemoteError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }

    /// The standard "this host does not implement that" error.
    #[must_use]
    pub fn unsupported(what: &str) -> Self {
        Self::new("unsupported", format!("this app does not support `{what}`"))
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({"kind": self.kind, "message": self.message})
    }

    /// Parse `{"kind", "message"}` (lenient: missing fields become placeholders).
    #[must_use]
    pub fn from_json(v: &Value) -> Self {
        Self::new(
            v["kind"].as_str().unwrap_or("error"),
            v["message"].as_str().unwrap_or("(no message)"),
        )
    }
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.kind)
    }
}

impl std::error::Error for RemoteError {}

/// A response line.
#[must_use]
pub fn response_line(id: &Value, result: Result<Value, RemoteError>) -> String {
    let v = match result {
        Ok(r) => json!({"id": id, "result": r}),
        Err(e) => json!({"id": id, "error": e.to_json()}),
    };
    v.to_string()
}

/// Port from [`PORT_ENV`], else [`DEFAULT_PORT`].
#[must_use]
pub fn port_from_env() -> u16 {
    std::env::var(PORT_ENV)
        .ok()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// Token from [`TOKEN_ENV`] (empty counts as unset).
#[must_use]
pub fn token_from_env() -> Option<String> {
    std::env::var(TOKEN_ENV).ok().filter(|t| !t.is_empty())
}

/// Compare secrets in time independent of where they differ, so a local attacker
/// cannot guess the token byte by byte by timing replies. (Overkill on loopback, but it
/// is the habit to have and costs nothing.)
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
