//! `lightgo-mcp`: an MCP server that lets an LLM inspect and edit LightGo worlds.
//!
//! **MCP** (Model Context Protocol) is how LLM clients (Claude Code, Claude Desktop, ...)
//! discover and call *tools* offered by local programs. The client starts this binary as a
//! child process and talks **JSON-RPC 2.0 over stdin/stdout**, one JSON message per line:
//!
//! ```text
//! client -> {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18",...}}
//! server <- {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},...}}
//! client -> {"jsonrpc":"2.0","method":"notifications/initialized"}          (no id: no reply)
//! client -> {"jsonrpc":"2.0","id":2,"method":"tools/list"}
//! client -> {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_entity","arguments":{"entity":"Crate"}}}
//! server <- {"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"{...}"}],"isError":false}}
//! ```
//!
//! stdout is reserved for protocol messages; logs go to stderr.
//!
//! Two backends behind the same tools:
//! - **live**: connected to a running app's `lg_remote` endpoint (127.0.0.1:27016); every
//!   edit goes into the app's own undo history and shows up in the game immediately;
//! - **offline**: an in-memory world inside this process, for building scene files
//!   without running the game.
//!
//! Besides tools, the server offers *resources* (the LLM operating manual
//! `lightgo://guide`, the cheat sheet `lightgo://level-conventions` and a generated type
//! catalog `lightgo://catalog`) and *prompts* (`build_level`, `inspect_and_fix`,
//! `tour_level`); see [`resources`].
//!
//! Walkthrough: `docs/learn/10-mcp-and-remote-control.md`. Manual for LLMs:
//! `docs/llm/mcp-guide.md`.

pub mod game_data;
pub mod package;
pub mod resources;
pub mod tools;

use std::io::{BufRead, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lg_command::{History, Scene, ScenePaths};
use lg_ecs::World;
use lg_engine::MoveConfig;
use lg_game::MeshLibrary;
use lg_reflect::ReflectWorldExt;
use lg_remote::protocol::{port_from_env, token_from_env};
use lg_remote::{ClientError, RemoteClient};
use serde_json::{Value, json};

use crate::tools::{Action, Tool};

/// MCP protocol revisions this server speaks, newest first. Our feature set (tools with
/// text and image content) is the same in all of them, so we simply echo the client's
/// version when we know it, and otherwise offer the newest.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Tools to inspect and edit a LightGo game world (Rust ECS engine). \
Before building or changing a level, read the resource lightgo://guide (operating manual with \
exact recipes) and lightgo://level-conventions (player size, step/jump limits, rules); \
lightgo://catalog lists every component with an example value. Weapons and the game mode are \
JSON files edited with get_game_data / set_game_data (kind weapons or mode). Call `status` first: it says whether you are connected to a live running app or working on an \
offline in-memory world (for scene files). Entities are addressed by stable id (number) or \
unique name (string). Learn value shapes with list_component_types / describe_type. Every edit \
is validated (types, ranges, read-only fields) and undoable with `undo`; errors explain how to \
fix the call. Positions are meters, +Y up; rotations accept {\"yaw_pitch_roll_deg\": [y, p, r]}. \
In the game client, level pieces are entities with Transform, StaticMesh {mesh: name} (`status` \
lists the mesh names), BoxCollider (local box; player collision follows it) and optional \
MaterialOverride {base_color: [r, g, b, a] linear} to recolor one piece. Lights are entities \
with Transform + DirectionalLight / PointLight / SpotLight (they shine along the entity's -Z); \
the Environment resource holds sky colors, ambient light and exposure.";

/// Default time to wait for a live reply.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Screenshots wait for the app to render a frame.
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(20);

/// JSON-RPC error codes (from the JSON-RPC 2.0 spec).
mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    /// MCP's code for `resources/read` of an unknown URI.
    pub const RESOURCE_NOT_FOUND: i64 = -32002;
}

/// How the server is set up.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Port of the live app's endpoint on 127.0.0.1.
    pub port: u16,
    pub token: Option<String>,
    /// Where scene files may be read and written.
    pub scene_paths: ScenePaths,
    /// Try to connect to a live app at startup.
    pub auto_connect: bool,
}

impl ServerConfig {
    /// From the environment: `LIGHTGO_REMOTE_PORT`, `LIGHTGO_REMOTE_TOKEN`,
    /// `LIGHTGO_PROJECT_ROOT` (default: the current directory, which is the project root
    /// when started from `.mcp.json`), `LIGHTGO_MCP_ALLOW` (comma-separated folders,
    /// default `assets,scenes`).
    #[must_use]
    pub fn from_env() -> Self {
        let root = std::env::var_os("LIGHTGO_PROJECT_ROOT")
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let scene_paths = match std::env::var("LIGHTGO_MCP_ALLOW") {
            Ok(list) if !list.trim().is_empty() => {
                ScenePaths::with_allowed(root, list.split(',').map(str::to_owned))
            }
            _ => ScenePaths::new(root),
        };
        Self {
            port: port_from_env(),
            token: token_from_env(),
            scene_paths,
            auto_connect: true,
        }
    }
}

/// A tool failure: shown to the LLM as an `isError` result.
#[derive(Debug, Clone)]
struct ToolError {
    kind: String,
    message: String,
}

impl ToolError {
    fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

impl From<lg_command::CommandError> for ToolError {
    fn from(e: lg_command::CommandError) -> Self {
        Self::new(e.kind(), e.to_string())
    }
}

/// What a successful tool call returns: MCP content blocks.
enum ToolOutput {
    Json(Value),
    Image { png_base64: String, summary: Value },
}

/// The offline world: what tools edit when no app is connected.
struct Offline {
    world: World,
    history: History,
}

impl Offline {
    fn new(paths: &ScenePaths) -> Self {
        let mut world = World::new();
        lg_engine::reflect::register_world_types(&mut world);
        // Registered resources should be present so they can be inspected and tuned
        // (and saved into the offline session's mental model of the game).
        world.insert_resource(MoveConfig::default());
        // Prefab files are read from (and written to) the same allowed folders as scenes.
        world.insert_resource(lg_command::PrefabLibrary::new(paths.clone()));
        Self {
            world,
            history: History::new(),
        }
    }
}

/// The MCP server state. Feed it lines with [`McpServer::handle_line`] (or run [`serve`]).
pub struct McpServer {
    config: ServerConfig,
    offline: Offline,
    /// The meshes a level may use (the default test level's), so offline edits get the
    /// same `StaticMesh` check as the live client. `None` if the file could not be read.
    meshes: Option<MeshLibrary>,
    live: Option<RemoteClient>,
    tools: Vec<Tool>,
    /// `package_game` jobs (`package.rs`), id = index + 1.
    package_jobs: Vec<lg_package::Job>,
}

impl McpServer {
    /// Create the server; with `auto_connect`, try the live app once (quietly).
    #[must_use]
    pub fn new(config: ServerConfig) -> Self {
        let meshes = load_mesh_library(&config.scene_paths, &[]);
        let mut server = Self {
            offline: Offline::new(&config.scene_paths),
            meshes,
            live: None,
            tools: tools::tools(),
            package_jobs: Vec::new(),
            config,
        };
        if server.config.auto_connect {
            match server.connect(server.config.port, server.config.token.clone()) {
                Ok(_) => log::info!("connected to the live app on port {}", server.config.port),
                Err(e) => log::info!("no live app ({}); starting in offline mode", e.message),
            }
        }
        server
    }

    /// Is a live app connected?
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.live.is_some()
    }

    /// Handle one input line; returns the reply line, if any (notifications get none).
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let reply = match serde_json::from_str::<Value>(line) {
            Ok(msg) => self.handle(&msg),
            Err(e) => Some(rpc_error(
                &Value::Null,
                code::PARSE_ERROR,
                &format!("parse error: {e}"),
            )),
        };
        reply.map(|v| v.to_string())
    }

    /// Handle one parsed JSON-RPC message.
    pub fn handle(&mut self, msg: &Value) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            // JSON-RPC batches (arrays) were removed from MCP in 2025-06-18.
            return Some(rpc_error(
                &Value::Null,
                code::INVALID_REQUEST,
                "expected a JSON-RPC request object (batches are not supported)",
            ));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // A response to a request we never send, or garbage: nothing to answer
            // unless it carries an id.
            return id.map(|id| rpc_error(&id, code::INVALID_REQUEST, "missing \"method\""));
        };
        let params = obj.get("params").cloned().unwrap_or(json!({}));
        // No id = notification (`notifications/initialized`, `notifications/cancelled`):
        // never answered.
        let id = id?;
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => {
                Ok(json!({"tools": self.tools.iter().map(Tool::to_json).collect::<Vec<_>>()}))
            }
            "tools/call" => self.tools_call(&params),
            "resources/list" => Ok(resources::list()),
            "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
            "resources/read" => self.resources_read(&params),
            "prompts/list" => Ok(resources::prompts_list()),
            "prompts/get" => {
                let name = params["name"].as_str().unwrap_or_default();
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                resources::prompt_get(name, &args).map_err(|m| (code::INVALID_PARAMS, m))
            }
            other => Err((code::METHOD_NOT_FOUND, format!("method not found: {other}"))),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((c, m)) => rpc_error(&id, c, &m),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params["protocolVersion"].as_str().unwrap_or("");
        let version = PROTOCOL_VERSIONS
            .iter()
            .find(|v| **v == asked)
            .unwrap_or(&PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": {"listChanged": false},
                "resources": {"listChanged": false, "subscribe": false},
                "prompts": {"listChanged": false},
            },
            "serverInfo": {"name": "lightgo-mcp", "title": "LightGo engine", "version": env!("CARGO_PKG_VERSION")},
            "instructions": INSTRUCTIONS,
        })
    }

    fn resources_read(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let uri = params["uri"].as_str().ok_or((
            code::INVALID_PARAMS,
            "resources/read needs params.uri".to_owned(),
        ))?;
        if let Some(text) = resources::static_text(uri) {
            return Ok(resources::contents(uri, "text/markdown", text.to_owned()));
        }
        if uri == resources::CATALOG_URI {
            let catalog = self.catalog().map_err(|e| {
                (
                    code::INVALID_PARAMS,
                    format!("catalog unavailable ({}): {}", e.kind, e.message),
                )
            })?;
            return Ok(resources::contents(
                uri,
                "application/json",
                serde_json::to_string_pretty(&catalog).unwrap_or_default(),
            ));
        }
        Err((
            code::RESOURCE_NOT_FOUND,
            format!(
                "resource not found: {uri}; resources: {}, {}, {}",
                resources::GUIDE_URI,
                resources::CONVENTIONS_URI,
                resources::CATALOG_URI
            ),
        ))
    }

    /// The type catalog of the world the tools work on. Offline: straight from the
    /// in-memory world's registry. Live: the app's own type list (it may register types
    /// this process does not know), with examples generated from each schema and default
    /// values from our registry where the type is known here too.
    fn catalog(&mut self) -> Result<Value, ToolError> {
        let mesh_note = "StaticMesh.mesh must be one of these names. The test level's \
                         (`<name>_cube/0`) are unit cubes (-0.5..0.5), so BoxCollider {} matches \
                         them at any Transform scale; names with a `<file stem>/` prefix come \
                         from the scene's extra glTF mesh_libraries (any shape: size their \
                         BoxCollider yourself)";
        if self.live.is_none() {
            let mut cat = lg_command::catalog::catalog(&self.offline.world)?;
            cat["mode"] = json!("offline");
            cat["meshes"] = json!(self.meshes.as_ref().map(MeshLibrary::names));
            cat["meshes_note"] = json!(mesh_note);
            fill_mesh_examples(&mut cat);
            return Ok(cat);
        }
        let types = self.command(&json!({"op": "list_component_types"}))?;
        let res = self.command(&json!({"op": "list_resources"}))?;
        let status = self.app_call("status", json!({}), CALL_TIMEOUT)?;
        let local = self.offline.world.registry();
        let entry = |t: &Value, default: Option<Value>| {
            lg_command::catalog::catalog_entry(
                t["name"].as_str().unwrap_or_default(),
                t["docs"].as_str(),
                &t["schema"],
                default,
            )
        };
        let components: Vec<Value> = types["types"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| {
                let default = local
                    .and_then(|r| lg_command::catalog::component_default(r, t["name"].as_str()?));
                entry(t, default)
            })
            .collect();
        let mut resources = Vec::new();
        for r in res["resources"].as_array().into_iter().flatten() {
            let name = r["name"].as_str().unwrap_or_default();
            let current = if r["present"] == true {
                self.command(&json!({"op": "get_resource", "resource": name}))
                    .ok()
                    .map(|v| v["value"].clone())
            } else {
                None
            };
            let mut e = entry(r, current);
            e["present"] = r["present"].clone();
            resources.push(e);
        }
        let mut cat = json!({
            "mode": "live",
            "components": components,
            "resources": resources,
            "meshes": status.get("meshes"),
            "meshes_note": mesh_note,
        });
        fill_mesh_examples(&mut cat);
        Ok(cat)
    }

    fn tools_call(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params["name"].as_str().ok_or((
            code::INVALID_PARAMS,
            "tools/call needs params.name".to_owned(),
        ))?;
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(a @ Value::Object(_)) => a.clone(),
            Some(_) => {
                return Err((
                    code::INVALID_PARAMS,
                    "params.arguments must be an object".to_owned(),
                ));
            }
        };
        let Some(action) = self.tools.iter().find(|t| t.name == name).map(|t| t.action) else {
            return Err((code::INVALID_PARAMS, format!("unknown tool: {name}")));
        };
        // Tool failures are *results* with isError (the LLM should read and fix them);
        // JSON-RPC errors are for protocol problems only. That is the MCP convention.
        Ok(match self.run(action, &args) {
            Ok(ToolOutput::Json(v)) => json!({
                "content": [{"type": "text", "text": v.to_string()}],
                "isError": false,
            }),
            Ok(ToolOutput::Image {
                png_base64,
                summary,
            }) => json!({
                "content": [
                    {"type": "image", "data": png_base64, "mimeType": "image/png"},
                    {"type": "text", "text": summary.to_string()},
                ],
                "isError": false,
            }),
            Err(e) => json!({
                "content": [{"type": "text", "text": format!("error ({}): {}", e.kind, e.message)}],
                "isError": true,
            }),
        })
    }

    fn run(&mut self, action: Action, args: &Value) -> Result<ToolOutput, ToolError> {
        match action {
            Action::Command(op) => {
                let mut cmd = args.clone();
                cmd["op"] = json!(op);
                self.command(&cmd).map(ToolOutput::Json)
            }
            Action::ExecuteCommand => {
                let cmd = args
                    .get("command")
                    .filter(|c| c.is_object())
                    .ok_or_else(|| {
                        ToolError::new(
                            "invalid_arguments",
                            "execute_command needs {\"command\": {\"op\": ..., ...}}",
                        )
                    })?;
                self.command(cmd).map(ToolOutput::Json)
            }
            Action::Status => Ok(ToolOutput::Json(self.status())),
            Action::Connect => {
                let port = match args.get("port") {
                    None | Some(Value::Null) => self.config.port,
                    Some(p) => p
                        .as_u64()
                        .and_then(|p| u16::try_from(p).ok())
                        .filter(|p| *p > 0)
                        .ok_or_else(|| {
                            ToolError::new("invalid_arguments", "port must be 1..=65535")
                        })?,
                };
                let token = args["token"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| self.config.token.clone());
                self.connect(port, token).map(ToolOutput::Json)
            }
            Action::Disconnect => {
                let was = self.live.take().map(|c| c.app().to_owned());
                Ok(ToolOutput::Json(json!({
                    "mode": "offline",
                    "disconnected_from": was,
                })))
            }
            Action::SaveScene => self.save_scene(args).map(ToolOutput::Json),
            Action::LoadScene => self.load_scene(args).map(ToolOutput::Json),
            Action::Screenshot => {
                let shot = self.app_call("screenshot", json!({}), SCREENSHOT_TIMEOUT)?;
                let png_base64 = shot["data_base64"].as_str().unwrap_or_default().to_owned();
                if png_base64.is_empty() {
                    return Err(ToolError::new("bad_reply", "the app sent no image data"));
                }
                Ok(ToolOutput::Image {
                    png_base64,
                    summary: json!({"width": shot["width"], "height": shot["height"], "mime": shot["mime"]}),
                })
            }
            Action::Logs => self
                .app_call("logs", args.clone(), CALL_TIMEOUT)
                .map(ToolOutput::Json),
            Action::Play => self
                .app_call("play", json!({}), CALL_TIMEOUT)
                .map(ToolOutput::Json),
            Action::Pause => self
                .app_call("pause", json!({}), CALL_TIMEOUT)
                .map(ToolOutput::Json),
            Action::Step => self
                .app_call("step", args.clone(), CALL_TIMEOUT)
                .map(ToolOutput::Json),
            Action::Stop => self
                .app_call("stop", json!({}), CALL_TIMEOUT)
                .map(ToolOutput::Json),
            Action::Editor(action) => {
                let mut params = args.clone();
                if !params.is_object() {
                    params = json!({});
                }
                params["action"] = json!(action);
                self.app_call("editor", params, CALL_TIMEOUT)
                    .map(ToolOutput::Json)
            }
            Action::GetGameData => game_data::get(self.config.scene_paths.root(), args)
                .map(ToolOutput::Json)
                .map_err(|e| ToolError::new("game_data", e)),
            Action::SetGameData => game_data::set(self.config.scene_paths.root(), args)
                .map(ToolOutput::Json)
                .map_err(|e| ToolError::new("game_data", e)),
            Action::PackageGame => {
                package::start(self.config.scene_paths.root(), args, &mut self.package_jobs)
                    .map(ToolOutput::Json)
                    .map_err(|e| ToolError::new("package", e))
            }
            Action::PackageStatus => package::status(args, &self.package_jobs)
                .map(ToolOutput::Json)
                .map_err(|e| ToolError::new("package", e)),
        }
    }

    fn live_addr(port: u16) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    }

    fn connect(&mut self, port: u16, token: Option<String>) -> Result<Value, ToolError> {
        let addr = Self::live_addr(port);
        match RemoteClient::connect(addr, token.as_deref(), Duration::from_secs(2)) {
            Ok(client) => {
                let out = json!({
                    "mode": "live",
                    "app": client.app(),
                    "address": addr.to_string(),
                    "note": "world tools now edit the live app; edits go into its undo history",
                });
                self.live = Some(client);
                Ok(out)
            }
            Err(ClientError::Remote(e)) => Err(ToolError::new(e.kind, e.message)),
            Err(e) => Err(ToolError::new(
                "not_connected",
                format!(
                    "no LightGo app is listening on {addr} ({e}). Start one with the remote \
                     endpoint enabled, e.g. `cargo run -p lg_remote --example headless_host`, \
                     then call connect again. Until then tools use the offline world."
                ),
            )),
        }
    }

    fn status(&mut self) -> Value {
        if let Some(client) = self.live.as_mut() {
            let app = client.app().to_owned();
            let addr = client.addr().to_string();
            match client.call("status", json!({}), CALL_TIMEOUT) {
                Ok(status) => {
                    return json!({"mode": "live", "address": addr, "app": app, "status": status});
                }
                Err(e) => {
                    self.live = None;
                    return json!({
                        "mode": "offline",
                        "note": format!("lost the connection to {app} ({e}); now offline, call connect to retry"),
                    });
                }
            }
        }
        json!({
            "mode": "offline",
            "entities": self.offline.world.len(),
            "can_undo": self.offline.history.can_undo(),
            "scene_folders": self.config.scene_paths.allowed(),
            "meshes": self.meshes.as_ref().map(MeshLibrary::names),
            "mesh_libraries": self.meshes.as_ref().map(lg_game::level::libraries_json),
            "note": format!(
                "No live app connected: tools edit an in-memory world; use save_scene/load_scene \
                 for files. To edit a running game, start an app with the remote endpoint (e.g. \
                 `cargo run -p lg_remote --example headless_host`) and call connect (port {}).",
                self.config.port
            ),
        })
    }

    /// Run a Command API command on the live app or the offline world.
    fn command(&mut self, cmd: &Value) -> Result<Value, ToolError> {
        match self.live.as_mut() {
            Some(_) => self.app_call("execute", json!({"command": cmd}), CALL_TIMEOUT),
            None => {
                // Same mesh-name check as the live client, so a scene built offline loads.
                let meshes = self.meshes.as_ref();
                Ok(self.offline.history.execute_value_checked(
                    &mut self.offline.world,
                    cmd,
                    &mut |w| meshes.map_or(Ok(()), |m| m.validate_world(w)),
                )?)
            }
        }
    }

    /// Call the live app. A broken connection drops back to offline mode (and says so).
    fn app_call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ToolError> {
        let Some(client) = self.live.as_mut() else {
            return Err(ToolError::new(
                "no_live_app",
                format!(
                    "no live app connected: `{method}` needs a running app (now in offline mode). \
                     Start one with the remote endpoint enabled, e.g. `cargo run -p lg_remote \
                     --example headless_host`, then call connect."
                ),
            ));
        };
        match client.call(method, params, timeout) {
            Ok(v) => Ok(v),
            Err(ClientError::Remote(e)) => Err(ToolError::new(e.kind, e.message)),
            Err(e) => {
                let app = client.app().to_owned();
                self.live = None;
                Err(ToolError::new(
                    "connection_lost",
                    format!(
                        "lost the connection to {app} ({e}). Now in offline mode: tools edit the \
                         in-memory world. Call connect to reconnect."
                    ),
                ))
            }
        }
    }

    fn save_scene(&mut self, args: &Value) -> Result<Value, ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::new("invalid_arguments", "save_scene needs path"))?;
        // Check the path *before* doing any work, so a bad path never touches anything.
        let file = self.config.scene_paths.resolve(path, true)?;
        let mut export = json!({"op": "export_scene"});
        if let Some(f) = args.get("filter").filter(|f| !f.is_null()) {
            export["filter"] = f.clone();
        }
        let reply = self.command(&export)?;
        let scene: Scene = serde_json::from_value(reply["scene"].clone())
            .map_err(|e| ToolError::new("bad_reply", format!("export returned no scene: {e}")))?;
        std::fs::write(&file, scene.to_json() + "\n")
            .map_err(|e| ToolError::new("io_error", format!("{}: {e}", file.display())))?;
        Ok(
            json!({"saved": path, "entities": scene.entities.len(), "prefab_instances": scene.instances.len()}),
        )
    }

    fn load_scene(&mut self, args: &Value) -> Result<Value, ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::new("invalid_arguments", "load_scene needs path"))?;
        let replace = args["replace"].as_bool().unwrap_or(false);
        let keep_ids = args["keep_ids"].as_bool().unwrap_or(true);
        let file = self.config.scene_paths.resolve(path, false)?;
        let text = std::fs::read_to_string(&file)
            .map_err(|e| ToolError::new("io_error", format!("{path}: {e}")))?;
        let scene = Scene::from_json(&text)?;
        let count = scene.entities.len() + scene.instances.len();
        // Offline, the scene's extra glTF mesh libraries define which StaticMesh names are
        // valid: load their mesh names (geometry only, no textures) like the client would.
        // A library missing on this machine is listed in `status` as not loaded; its
        // entities still load (they would not be drawn).
        if self.live.is_none() && !scene.mesh_libraries.is_empty() {
            self.meshes = load_mesh_library(&self.config.scene_paths, &scene.mesh_libraries);
        }
        let import = json!({"op": "import_scene", "scene": scene, "keep_ids": keep_ids});
        if replace {
            if self.live.is_some() {
                return Err(ToolError::new(
                    "not_supported_live",
                    "replace=true only works offline (it would delete the running game's \
                     entities, players included). Use replace=false to add the scene's \
                     entities as one undoable step, or disconnect first.",
                ));
            }
            // Like opening a file: fresh world and history; the old one is dropped only if
            // the load succeeds.
            let mut fresh = Offline::new(&self.config.scene_paths);
            let meshes = self.meshes.as_ref();
            fresh
                .history
                .execute_value_checked(&mut fresh.world, &import, &mut |w| {
                    meshes.map_or(Ok(()), |m| m.validate_world(w))
                })?;
            fresh.history.clear();
            self.offline = fresh;
            return Ok(json!({"loaded": path, "entities": count, "replaced": true}));
        }
        self.command(&import)?;
        Ok(
            json!({"loaded": path, "entities": count, "replaced": false, "undo": "one undo removes them again"}),
        )
    }
}

/// `StaticMesh {}` means mesh `""`, which no app accepts: make its examples name the
/// first loaded mesh, so every example in the catalog works as given.
fn fill_mesh_examples(catalog: &mut Value) {
    let Some(first) = catalog["meshes"].get(0).cloned() else {
        return;
    };
    for entry in catalog["components"].as_array_mut().into_iter().flatten() {
        if entry["name"] == "StaticMesh" {
            entry["minimal_example"] = json!({"mesh": first});
            if entry["default_value"].is_object() {
                entry["default_value"]["mesh"] = first.clone();
            }
        }
    }
}

/// The meshes scene levels use: the default test level, from the project root or (when
/// the server runs elsewhere) from this source tree, plus the extra glTF `libraries` of a
/// scene (prefixed names, see `lg_game::MeshLibrary`).
fn load_mesh_library(paths: &ScenePaths, libraries: &[String]) -> Option<MeshLibrary> {
    let rel = Path::new(lg_game::level::DEFAULT_LEVEL);
    let candidates = [
        paths.root().join(rel),
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(rel),
    ];
    let file = candidates.iter().find(|p| p.exists())?;
    match lg_assets::load_gltf(file) {
        Ok(mut scene) => {
            let mut library = MeshLibrary::from_scene(&scene);
            lg_game::load_mesh_libraries(&mut scene, &mut library, libraries, paths);
            Some(library)
        }
        Err(e) => {
            log::warn!("cannot read the mesh library {}: {e:#}", file.display());
            None
        }
    }
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Serve MCP over a line-based reader/writer (stdin/stdout in the binary, in-memory
/// buffers in tests) until the input ends.
///
/// # Errors
/// If reading or writing fails.
pub fn serve(
    input: impl BufRead,
    mut output: impl Write,
    server: &mut McpServer,
) -> std::io::Result<()> {
    for line in input.lines() {
        // Invalid UTF-8 on the input becomes a parse error reply, not an exit.
        let line = match line {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                let reply = rpc_error(&Value::Null, code::PARSE_ERROR, "input is not UTF-8");
                writeln!(output, "{reply}")?;
                output.flush()?;
                continue;
            }
            Err(e) => return Err(e),
        };
        if let Some(reply) = server.handle_line(&line) {
            writeln!(output, "{reply}")?;
            // Flush every message: the client waits for it, and stdout is block-buffered
            // when it is a pipe.
            output.flush()?;
        }
    }
    Ok(())
}
