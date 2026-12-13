//! [`RemoteClient`]: the tool side (used by the MCP server, tests and scripts).
//!
//! Deliberately simple: blocking, one request at a time. The MCP server handles one tool
//! call at a time anyway, and blocking code is much easier to follow than async.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::{Value, json};

use crate::protocol::{MAX_LINE_BYTES, RemoteError};

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Connecting, sending or receiving failed (app closed, timeout). The connection
    /// should be considered dead.
    Io(String),
    /// The app answered with an error (bad command, unsupported, unauthorized...).
    Remote(RemoteError),
    /// The app sent something that is not a valid reply.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Io(e) => write!(f, "connection error: {e}"),
            ClientError::Remote(e) => write!(f, "{e}"),
            ClientError::Protocol(e) => write!(f, "protocol error: {e}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// A connection to a running app's endpoint.
pub struct RemoteClient {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    next_id: u64,
    addr: SocketAddr,
    app: String,
}

impl RemoteClient {
    /// Connect and say `hello` (with the token, if any). Fails fast (`timeout`) when no
    /// app is listening.
    ///
    /// # Errors
    /// If nothing listens there, or the app rejects the token.
    pub fn connect(
        addr: SocketAddr,
        token: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| ClientError::Io(e.to_string()))?;
        let _ = stream.set_nodelay(true);
        let writer = stream
            .try_clone()
            .map_err(|e| ClientError::Io(e.to_string()))?;
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
            addr,
            app: String::new(),
        };
        let mut params = json!({"client": "lg_remote"});
        if let Some(t) = token {
            params["token"] = json!(t);
        }
        let hello = client.call("hello", params, timeout)?;
        client.app = hello["app"].as_str().unwrap_or("?").to_owned();
        Ok(client)
    }

    /// The app name the endpoint reported.
    #[must_use]
    pub fn app(&self) -> &str {
        &self.app
    }

    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Send one request and wait (up to `timeout`) for its reply.
    ///
    /// # Errors
    /// See [`ClientError`].
    pub fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"id": id, "method": method, "params": params}).to_string();
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .map_err(|e| ClientError::Io(e.to_string()))?;
        self.reader
            .get_ref()
            .set_read_timeout(Some(timeout))
            .map_err(|e| ClientError::Io(e.to_string()))?;
        loop {
            let mut buf = String::new();
            let n = (&mut self.reader)
                .take(MAX_LINE_BYTES as u64 + 1)
                .read_line(&mut buf)
                .map_err(|e| match e.kind() {
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                        ClientError::Io(format!(
                            "no reply to `{method}` within {:.0?} (is the app frozen or paused in a debugger?)",
                            timeout
                        ))
                    }
                    _ => ClientError::Io(e.to_string()),
                })?;
            if n == 0 {
                return Err(ClientError::Io("the app closed the connection".into()));
            }
            let reply: Value = serde_json::from_str(buf.trim())
                .map_err(|e| ClientError::Protocol(format!("invalid reply: {e}")))?;
            // A null id is a connection-level error (e.g. "unauthorized" before any id
            // was read); anything else not ours is a stale reply from an earlier timeout.
            if reply["id"] != json!(id) && !reply["id"].is_null() {
                continue;
            }
            if let Some(err) = reply.get("error") {
                return Err(ClientError::Remote(RemoteError::from_json(err)));
            }
            return reply
                .get("result")
                .cloned()
                .ok_or_else(|| ClientError::Protocol("reply has neither result nor error".into()));
        }
    }
}
