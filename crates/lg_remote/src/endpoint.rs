//! [`RemoteEndpoint`]: the server side, hosted by an app (client, editor, headless host).
//!
//! ## Threads, and why the World never leaves the main thread
//!
//! ```text
//!  tool A ──TCP──> [reader A] ─┐                       ┌─> [writer A] ──TCP──> tool A
//!  tool B ──TCP──> [reader B] ─┼─> request channel ──> │   pump(&mut world)  (main loop,
//!                  [accept]    ┘   (FIFO, bounded)     └─> [writer B]          once/frame)
//! ```
//!
//! Sockets block, and a game loop must never block. So all networking runs on helper
//! threads: one accepts connections, and each connection has a *reader* (parses lines,
//! checks the token) and a *writer* (sends reply lines). Readers put requests on one
//! channel. The app calls [`RemoteEndpoint::pump`] once per frame, on its own thread; that
//! is the only place the `World` is touched. No `Mutex<World>`, no locking in systems,
//! no data races by construction: the World stays single-threaded and the channel is the
//! only meeting point. The cost is latency of up to one frame per request, which no tool
//! notices.
//!
//! Each request carries a [`Responder`], a handle to *its* connection's writer, so replies
//! go to the right client even with several connected, and a reply can be sent later
//! (a screenshot finishes a frame or two after it is requested, when the GPU is done).
//!
//! ## Security model
//!
//! - Binds `127.0.0.1` only: other machines cannot connect at all.
//! - Optional shared token ([`TOKEN_ENV`](crate::TOKEN_ENV)): on a shared machine, other
//!   local users' processes can reach loopback ports, so the first message must be a
//!   `hello` carrying the token, or the connection is closed.
//! - It can only do what the Command API and the host's hooks allow: no file access, no
//!   shell. Scene files are read and written by the *tool* (the MCP server), which
//!   enforces the path allowlist.
//! - Robust against garbage: oversized lines, invalid JSON and unknown methods get an
//!   error reply; nothing a client sends can panic the app (see the fuzz test).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use lg_command::{Command, History};
use lg_core::log_capture::{self, Level, LogQuery};
use lg_ecs::World;
use lg_engine::CurrentTick;
use serde_json::{Map, Value, json};

use crate::base64;
use crate::protocol::{
    DEFAULT_PORT, MAX_LINE_BYTES, METHODS, PROTOCOL_VERSION, RemoteError, constant_time_eq,
    port_from_env, response_line, token_from_env,
};

/// How an endpoint is set up.
#[derive(Debug, Clone)]
pub struct RemoteConfig {
    /// TCP port on 127.0.0.1. `0` picks a free one (tests); see
    /// [`RemoteEndpoint::local_addr`].
    pub port: u16,
    /// Shared secret the client must send in `hello`. `None` = no check.
    pub token: Option<String>,
    /// Reported by `hello` and `status` (e.g. `"client"`, `"editor"`).
    pub app_name: String,
    /// Connections beyond this are refused (each costs two threads).
    pub max_clients: usize,
    /// Requests handled per `pump` call at most, so a flood of requests cannot stall a
    /// frame; the rest wait for the next frame.
    pub max_requests_per_pump: usize,
}

impl RemoteConfig {
    /// Defaults: port 27016, no token.
    #[must_use]
    pub fn new(app_name: impl Into<String>) -> Self {
        Self {
            port: DEFAULT_PORT,
            token: None,
            app_name: app_name.into(),
            max_clients: 8,
            max_requests_per_pump: 64,
        }
    }

    /// Port and token from `LIGHTGO_REMOTE_PORT` / `LIGHTGO_REMOTE_TOKEN`.
    #[must_use]
    pub fn from_env(app_name: impl Into<String>) -> Self {
        Self {
            port: port_from_env(),
            token: token_from_env(),
            ..Self::new(app_name)
        }
    }
}

/// The reply handle of one request. Call exactly one of [`Responder::ok`],
/// [`Responder::err`] or [`Responder::png`]; it may be stored and completed in a later
/// frame, and it is `Send`, so a render thread may complete it.
///
/// Dropping it unanswered sends an error, so a client never waits forever.
#[derive(Debug)]
pub struct Responder {
    id: Value,
    out: Option<Sender<String>>,
}

impl Responder {
    /// The request's id (as sent by the client).
    #[must_use]
    pub fn id(&self) -> &Value {
        &self.id
    }

    pub fn ok(mut self, result: Value) {
        self.send(Ok(result));
    }

    pub fn err(mut self, error: RemoteError) {
        self.send(Err(error));
    }

    /// Reply with an image: `{"mime": "image/png", "width", "height", "data_base64"}`.
    pub fn png(self, png: &[u8], width: u32, height: u32) {
        self.ok(json!({
            "mime": "image/png",
            "width": width,
            "height": height,
            "data_base64": base64::encode(png),
        }));
    }

    /// `Ok` -> result, `Err` -> error.
    pub fn send_result(mut self, result: Result<Value, RemoteError>) {
        self.send(result);
    }

    fn send(&mut self, result: Result<Value, RemoteError>) {
        if let Some(out) = self.out.take() {
            // The client may be gone; then there is nobody to tell.
            let _ = out.send(response_line(&self.id, result));
        }
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        if self.out.is_some() {
            self.send(Err(RemoteError::new(
                "dropped",
                "the app dropped this request without answering (is it shutting down?)",
            )));
        }
    }
}

/// App-specific hooks. Every method has a default ("unsupported" or nothing), so a host
/// implements only what it can do. All are called from [`RemoteEndpoint::pump`], i.e. on
/// the app's own thread with the World borrowed.
///
/// Logs are not a hook: the endpoint answers `logs` on its network thread straight from
/// `lg_core`'s ring buffer, so they still work when the app's main loop is stuck, which
/// is exactly when you want them.
pub trait RemoteHost {
    /// Extra `status` fields, e.g. `{"mode": "playing", "fps": 143.8, "paused": false}`.
    /// The endpoint adds `app`, `tick` (from the [`CurrentTick`] resource), `entities`,
    /// `can_undo`, `can_redo` and `clients`.
    fn status(&mut self, _world: &World) -> Map<String, Value> {
        Map::new()
    }

    /// Capture the screen as PNG and reply with [`Responder::png`], now or in a later
    /// frame (keep the responder until the GPU readback is done).
    fn screenshot(&mut self, _world: &mut World, reply: Responder) {
        reply.err(RemoteError::unsupported("screenshot"));
    }

    /// Resume the simulation.
    ///
    /// # Errors
    /// `unsupported` by default.
    fn play(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        Err(RemoteError::unsupported("play"))
    }

    /// Pause the simulation (rendering and the endpoint keep running).
    ///
    /// # Errors
    /// `unsupported` by default.
    fn pause(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        Err(RemoteError::unsupported("pause"))
    }

    /// While paused, advance exactly `ticks` simulation ticks.
    ///
    /// # Errors
    /// `unsupported` by default.
    fn step(&mut self, _world: &mut World, _ticks: u32) -> Result<Value, RemoteError> {
        Err(RemoteError::unsupported("step"))
    }

    /// Leave play mode: the editor drops the play copy of the scene and goes back to the
    /// world as it was before `play` (like its Stop button). Hosts without a separate play
    /// mode either refuse or map it onto something close (the demo host pauses).
    ///
    /// # Errors
    /// `unsupported` by default.
    fn stop(&mut self, _world: &mut World) -> Result<Value, RemoteError> {
        Err(RemoteError::unsupported("stop"))
    }

    /// Editor UI state that is not part of the world: the selection and the document
    /// being edited (a scene, or a prefab open in isolation). `params.action` says what:
    /// `get_selection`, `select` (`ids`), `open_prefab` (`path`), `close_prefab`
    /// (`save`). Only the editor implements it.
    ///
    /// # Errors
    /// `unsupported` by default.
    fn editor(&mut self, _world: &mut World, _params: &Value) -> Result<Value, RemoteError> {
        Err(RemoteError::unsupported("editor"))
    }

    /// Gate *before* a command runs. Return an error to refuse it without touching the
    /// world, e.g. a client in online play refuses everything that
    /// [`changes_world`](lg_command::Command::changes_world): its world mirrors the
    /// server's, so local edits would be meaningless (and overwritten).
    ///
    /// # Errors
    /// Never by default (everything is allowed).
    fn check_command(&mut self, _command: &Command) -> Result<(), RemoteError> {
        Ok(())
    }

    /// Check the world *after* a mutating command (not after queries, undo or redo).
    /// Return `Err(reason)` to have the command rolled back and the caller told why
    /// (error kind `rejected`). For rules the command layer cannot know, e.g. "a
    /// `StaticMesh` must name a mesh the renderer has loaded".
    ///
    /// # Errors
    /// Never by default.
    fn validate_world(&mut self, _world: &World) -> Result<(), String> {
        Ok(())
    }
}

/// A host with no hooks: commands, status and logs only.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoHooks;
impl RemoteHost for NoHooks {}

/// A request waiting for `pump`.
struct Incoming {
    method: String,
    params: Value,
    reply: Responder,
}

/// State shared with the network threads.
struct Shared {
    shutdown: AtomicBool,
    /// Clones of open connections, so `Drop` can shut them down (unblocking readers).
    streams: Mutex<Vec<(u64, TcpStream)>>,
    clients: AtomicUsize,
    next_conn: AtomicU64,
}

/// A local control endpoint. Start it once, call [`RemoteEndpoint::pump`] every frame.
/// Dropping it closes the port and all connections.
///
/// ```no_run
/// # use lg_remote::{RemoteConfig, RemoteEndpoint, NoHooks};
/// let mut world = lg_ecs::World::new();
/// let mut endpoint = RemoteEndpoint::start(RemoteConfig::from_env("my_app")).unwrap();
/// loop {
///     // ... run the frame ...
///     endpoint.pump(&mut world, &mut NoHooks);
/// }
/// ```
pub struct RemoteEndpoint {
    requests: Receiver<Incoming>,
    history: History,
    addr: SocketAddr,
    shared: Arc<Shared>,
    accept_thread: Option<JoinHandle<()>>,
    app_name: String,
    max_per_pump: usize,
}

impl RemoteEndpoint {
    /// Bind `127.0.0.1:port` and start the network threads.
    ///
    /// # Errors
    /// If the port cannot be bound (in use: another app already hosts an endpoint; set
    /// `LIGHTGO_REMOTE_PORT` to use another).
    pub fn start(config: RemoteConfig) -> std::io::Result<Self> {
        // Loopback only, never 0.0.0.0: see the security model in the module docs.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, config.port))?;
        let addr = listener.local_addr()?;
        // Bounded: if the app stops pumping, readers block (back-pressure on the TCP
        // connection) instead of queueing requests without limit.
        let (tx, requests) = mpsc::sync_channel::<Incoming>(1024);
        let shared = Arc::new(Shared {
            shutdown: AtomicBool::new(false),
            streams: Mutex::new(Vec::new()),
            clients: AtomicUsize::new(0),
            next_conn: AtomicU64::new(0),
        });
        let accept_thread = {
            let shared = shared.clone();
            let config = config.clone();
            std::thread::Builder::new()
                .name("lg_remote accept".into())
                .spawn(move || accept_loop(&listener, &tx, &shared, &config))?
        };
        log::info!(
            "remote control endpoint listening on {addr}{}",
            if config.token.is_some() {
                " (token required)"
            } else {
                ""
            }
        );
        Ok(Self {
            requests,
            history: History::new(),
            addr,
            shared,
            accept_thread: Some(accept_thread),
            app_name: config.app_name,
            max_per_pump: config.max_requests_per_pump.max(1),
        })
    }

    /// The bound address (useful with port 0).
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Connected clients right now.
    #[must_use]
    pub fn client_count(&self) -> usize {
        self.shared.clients.load(Ordering::Relaxed)
    }

    /// The undo history [`RemoteEndpoint::pump`] runs remote commands through. (An app
    /// with its own history passes it to [`RemoteEndpoint::pump_with_history`] instead.)
    pub fn history_mut(&mut self) -> &mut History {
        &mut self.history
    }

    /// Handle queued requests (at most `max_requests_per_pump`), in arrival order.
    /// Call once per frame from the thread that owns `world`. Returns how many ran.
    ///
    /// Commands use the endpoint's own [`History`] ([`RemoteEndpoint::history_mut`]); its
    /// change events are dropped, since nobody else reads them. An app with its own undo
    /// stack (the editor) uses [`RemoteEndpoint::pump_with_history`] instead.
    pub fn pump(&mut self, world: &mut World, host: &mut dyn RemoteHost) -> usize {
        let mut history = std::mem::take(&mut self.history);
        let handled = self.pump_with_history(world, &mut history, host);
        history.drain_events();
        self.history = history;
        handled
    }

    /// Like [`RemoteEndpoint::pump`], but commands run through the caller's `history`.
    ///
    /// Why: the editor wants *one* undo stack for everything, so Ctrl+Z undoes the last
    /// edit whether a human made it in the inspector or an LLM made it through MCP, and
    /// the LLM's `undo` undoes the human's last edit too. The change events of remote
    /// commands stay in `history` for the app to drain (the editor refreshes panels, drops
    /// a selection whose entity was deleted, marks the scene as modified).
    pub fn pump_with_history(
        &mut self,
        world: &mut World,
        history: &mut History,
        host: &mut dyn RemoteHost,
    ) -> usize {
        let mut handled = 0;
        while handled < self.max_per_pump {
            match self.requests.try_recv() {
                Ok(req) => {
                    handled += 1;
                    self.dispatch(world, history, host, req);
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        handled
    }

    /// Turn the endpoint into an `App` system (`app.add_system(Stage::Update, ..)`), for
    /// hosts whose hooks need nothing but the World.
    pub fn into_system<H: RemoteHost + Send + 'static>(
        mut self,
        mut host: H,
    ) -> impl FnMut(&mut World) + Send + 'static {
        move |world: &mut World| {
            self.pump(world, &mut host);
        }
    }

    fn dispatch(
        &self,
        world: &mut World,
        history: &mut History,
        host: &mut dyn RemoteHost,
        req: Incoming,
    ) {
        let Incoming {
            method,
            params,
            reply,
        } = req;
        match method.as_str() {
            "execute" => {
                let Some(command) = params.get("command") else {
                    return reply.err(RemoteError::new(
                        "invalid_params",
                        "execute needs params.command, e.g. {\"command\": {\"op\": \"list_entities\"}}",
                    ));
                };
                // Parse once up front for the host's gate. A command that does not even
                // parse goes on to `execute_value_checked`, which produces the detailed
                // error message.
                if let Ok(cmd) = serde_json::from_value::<Command>(command.clone()) {
                    if let Err(e) = host.check_command(&cmd) {
                        return reply.err(e);
                    }
                }
                let result = history
                    .execute_value_checked(world, command, &mut |w| host.validate_world(w))
                    .map_err(|e| RemoteError::new(e.kind(), e.to_string()));
                reply.send_result(result);
            }
            "status" => {
                let mut status = Map::new();
                status.insert("app".into(), json!(self.app_name));
                if let Some(tick) = world.resource::<CurrentTick>() {
                    status.insert("tick".into(), json!(tick.0.0));
                }
                status.extend(host.status(world));
                status.insert("entities".into(), json!(world.len()));
                status.insert("can_undo".into(), json!(history.can_undo()));
                status.insert("can_redo".into(), json!(history.can_redo()));
                status.insert("clients".into(), json!(self.client_count()));
                reply.ok(Value::Object(status));
            }
            "screenshot" => host.screenshot(world, reply),
            "play" => reply.send_result(host.play(world)),
            "pause" => reply.send_result(host.pause(world)),
            "stop" => reply.send_result(host.stop(world)),
            "editor" => reply.send_result(host.editor(world, &params)),
            "step" => {
                let ticks = match params.get("ticks") {
                    None | Some(Value::Null) => Some(1),
                    Some(v) => v.as_u64().filter(|t| (1..=100_000).contains(t)),
                };
                match ticks {
                    Some(t) => reply.send_result(host.step(world, t as u32)),
                    None => reply.err(RemoteError::new(
                        "invalid_params",
                        "step needs params.ticks: an integer from 1 to 100000",
                    )),
                }
            }
            // Readers only forward known methods; this is defensive.
            other => reply.err(unknown_method(other)),
        }
    }
}

impl Drop for RemoteEndpoint {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        // Unblock readers: shutting a socket down makes a blocked `read` return.
        for (_, s) in self
            .shared
            .streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            let _ = s.shutdown(Shutdown::Both);
        }
        // Unblock `accept` by connecting to ourselves; it then sees the flag and exits.
        let _ = TcpStream::connect(self.addr);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
    }
}

fn unknown_method(method: &str) -> RemoteError {
    RemoteError::new(
        "unknown_method",
        format!(
            "unknown method `{method}`{}; methods are: {}",
            suggest(method),
            METHODS.join(", ")
        ),
    )
}

/// " (did you mean `x`?)" for a method sharing the first three characters. (Characters,
/// not bytes: slicing a `&str` at a byte index inside a multi-byte character panics, and
/// method names come from untrusted clients.)
fn suggest(method: &str) -> String {
    let prefix: String = method.chars().take(3).collect();
    if prefix.is_empty() {
        return String::new();
    }
    METHODS
        .iter()
        .find(|m| m.starts_with(&prefix))
        .map(|m| format!(" (did you mean `{m}`?)"))
        .unwrap_or_default()
}

fn accept_loop(
    listener: &TcpListener,
    tx: &SyncSender<Incoming>,
    shared: &Arc<Shared>,
    config: &RemoteConfig,
) {
    for stream in listener.incoming() {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let mut stream = match stream {
            Ok(s) => s,
            Err(e) => {
                // E.g. out of file descriptors: wait a bit instead of spinning.
                log::debug!("remote accept failed: {e}");
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
        };
        if shared.clients.load(Ordering::SeqCst) >= config.max_clients {
            let line = response_line(
                &Value::Null,
                Err(RemoteError::new(
                    "too_many_clients",
                    format!("at most {} tools may connect at once", config.max_clients),
                )),
            );
            let _ = stream.write_all(format!("{line}\n").as_bytes());
            continue;
        }
        let id = shared.next_conn.fetch_add(1, Ordering::Relaxed);
        let Ok(clone) = stream.try_clone() else {
            continue;
        };
        shared
            .streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id, clone));
        shared.clients.fetch_add(1, Ordering::SeqCst);
        let (tx, shared2, config) = (tx.clone(), shared.clone(), config.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("lg_remote conn {id}"))
            .spawn(move || {
                serve_connection(stream, &tx, &config);
                shared2
                    .streams
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .retain(|(i, _)| *i != id);
                shared2.clients.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            shared.clients.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Read one line of at most `MAX_LINE_BYTES`. `Ok(None)` at end of stream.
fn read_line_limited(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> std::io::Result<Option<()>> {
    buf.clear();
    let n = reader
        .take(MAX_LINE_BYTES as u64 + 1)
        .read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("request line longer than {MAX_LINE_BYTES} bytes"),
        ));
    }
    Ok(Some(()))
}

/// One connection: this thread reads, a helper thread writes.
fn serve_connection(stream: TcpStream, tx: &SyncSender<Incoming>, config: &RemoteConfig) {
    // Small request/response messages: send them now instead of waiting to batch
    // (Nagle's algorithm would add up to ~40 ms per reply).
    let _ = stream.set_nodelay(true);
    let Ok(mut write_half) = stream.try_clone() else {
        return;
    };
    let (out, out_rx) = mpsc::channel::<String>();
    // The writer ends when every `Sender` is gone: ours (when this function returns) and
    // those inside pending `Responder`s (when the app answers them).
    let writer = std::thread::Builder::new()
        .name("lg_remote writer".into())
        .spawn(move || {
            for line in out_rx {
                if write_half
                    .write_all(line.as_bytes())
                    .and_then(|()| write_half.write_all(b"\n"))
                    .is_err()
                {
                    break;
                }
            }
        });
    if writer.is_err() {
        return;
    }

    let reply_now = |id: &Value, result: Result<Value, RemoteError>| {
        let _ = out.send(response_line(id, result));
    };
    let mut authed = config.token.is_none();
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        match read_line_limited(&mut reader, &mut buf) {
            Ok(Some(())) => {}
            Ok(None) => break,
            Err(e) => {
                reply_now(
                    &Value::Null,
                    Err(RemoteError::new("invalid_request", e.to_string())),
                );
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let (id, method, params) = match parse_request(text) {
            Ok(r) => r,
            Err((id, e)) => {
                reply_now(&id, Err(e));
                if !authed {
                    break;
                }
                continue;
            }
        };
        if !authed {
            let ok = method == "hello"
                && params["token"].as_str().is_some_and(|t| {
                    constant_time_eq(
                        t.as_bytes(),
                        config.token.as_deref().unwrap_or("").as_bytes(),
                    )
                });
            if !ok {
                reply_now(
                    &id,
                    Err(RemoteError::new(
                        "unauthorized",
                        "this endpoint requires a token: send {\"id\": 1, \"method\": \"hello\", \
                         \"params\": {\"token\": \"...\"}} first (the value of LIGHTGO_REMOTE_TOKEN)",
                    )),
                );
                log::warn!("remote: rejected a connection with a missing or wrong token");
                break;
            }
            authed = true;
        }
        match method.as_str() {
            "hello" => reply_now(
                &id,
                Ok(json!({"app": config.app_name, "protocol": PROTOCOL_VERSION})),
            ),
            "logs" => reply_now(&id, logs(&params)),
            m if METHODS.contains(&m) => {
                let req = Incoming {
                    method,
                    params,
                    reply: Responder {
                        id,
                        out: Some(out.clone()),
                    },
                };
                // Blocks if 1024 requests are already waiting (back-pressure); fails
                // only when the endpoint was dropped.
                if tx.send(req).is_err() {
                    break;
                }
            }
            m => reply_now(&id, Err(unknown_method(m))),
        }
    }
}

type Request = (Value, String, Value);

/// Split a request line into (id, method, params), or an error reply (with the id if
/// one could be read).
fn parse_request(text: &str) -> Result<Request, (Value, RemoteError)> {
    let v: Value = serde_json::from_str(text).map_err(|e| {
        (
            Value::Null,
            RemoteError::new("parse_error", format!("not valid JSON: {e}")),
        )
    })?;
    let Value::Object(mut obj) = v else {
        return Err((
            Value::Null,
            RemoteError::new(
                "invalid_request",
                "a request is a JSON object {\"id\", \"method\", \"params\"}",
            ),
        ));
    };
    let id = obj.remove("id").unwrap_or(Value::Null);
    let Some(method) = obj.get("method").and_then(Value::as_str).map(str::to_owned) else {
        return Err((
            id,
            RemoteError::new("invalid_request", "missing \"method\" (a string)"),
        ));
    };
    let params = match obj.remove("params") {
        None | Some(Value::Null) => json!({}),
        Some(p @ Value::Object(_)) => p,
        Some(_) => {
            return Err((
                id,
                RemoteError::new("invalid_params", "\"params\" must be an object"),
            ));
        }
    };
    Ok((id, method, params))
}

/// `logs` request, answered on the network thread from the global ring buffer.
fn logs(params: &Value) -> Result<Value, RemoteError> {
    let level = match params.get("level").and_then(Value::as_str) {
        None => Level::Trace,
        Some(l) => l.parse::<Level>().map_err(|_| {
            RemoteError::new(
                "invalid_params",
                format!("unknown level {l:?}; use error, warn, info, debug or trace"),
            )
        })?,
    };
    let query = LogQuery {
        min_level: level,
        target: params
            .get("target")
            .and_then(Value::as_str)
            .map(str::to_owned),
        contains: params
            .get("contains")
            .and_then(Value::as_str)
            .map(str::to_owned),
        after: params.get("after").and_then(Value::as_u64),
        lines: params
            .get("lines")
            .and_then(Value::as_u64)
            .map_or(100, |n| n.min(log_capture::CAPACITY as u64) as usize),
    };
    let lines: Vec<Value> = log_capture::tail(&query)
        .into_iter()
        .map(|l| {
            json!({"seq": l.seq, "unix_ms": l.unix_ms, "level": l.level.as_str(),
                   "target": l.target, "message": l.message})
        })
        .collect();
    Ok(json!({"lines": lines, "next_seq": log_capture::next_seq()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_request_shapes() {
        assert!(parse_request(r#"{"id": 1, "method": "status"}"#).is_ok());
        let (id, e) = parse_request(r#"{"id": 7, "params": {}}"#).unwrap_err();
        assert_eq!((id, e.kind.as_str()), (json!(7), "invalid_request"));
        assert_eq!(parse_request("[1]").unwrap_err().1.kind, "invalid_request");
        assert_eq!(parse_request("{").unwrap_err().1.kind, "parse_error");
        assert_eq!(
            parse_request(r#"{"id": 1, "method": "x", "params": 3}"#)
                .unwrap_err()
                .1
                .kind,
            "invalid_params"
        );
    }

    #[test]
    fn unknown_methods_get_suggestions() {
        let e = unknown_method("stat");
        assert!(e.message.contains("did you mean `status`"), "{e}");
        assert!(unknown_method("").message.contains("methods are"));
    }
}
