//! MCP server tests: JSON-RPC handshake, tools/list, tools/call, offline scenes with the
//! path allowlist, and live mode against the demo host over real loopback TCP.

use std::io::Cursor;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use lg_command::ScenePaths;
use lg_engine::App;
use lg_math::Transform;
use lg_remote::demo::{DemoHost, demo_app, run_loop};
use lg_remote::{RemoteClient, RemoteConfig, RemoteEndpoint, base64};
use mcp::{McpServer, ServerConfig, serve};
use serde_json::{Value, json};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lg_mcp_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scenes")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    dir
}

fn offline_server(root: &std::path::Path) -> McpServer {
    McpServer::new(ServerConfig {
        port: 1, // nothing listens there
        token: None,
        scene_paths: ScenePaths::new(root),
        auto_connect: false,
    })
}

/// Send a request, return the reply.
fn rpc(s: &mut McpServer, id: u64, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
    let reply: Value = serde_json::from_str(&s.handle_line(&line).expect("a reply")).unwrap();
    assert_eq!(reply["jsonrpc"], "2.0");
    assert_eq!(reply["id"], id);
    reply
}

/// Call a tool; returns (is_error, text of the first text block, full result).
fn call(s: &mut McpServer, name: &str, args: Value) -> (bool, String, Value) {
    let r = rpc(
        s,
        99,
        "tools/call",
        json!({"name": name, "arguments": args}),
    );
    let result = r["result"].clone();
    assert!(result.is_object(), "{r}");
    let text = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "text")
        .and_then(|c| c["text"].as_str())
        .unwrap_or_default()
        .to_owned();
    (result["isError"].as_bool().unwrap(), text, result)
}

/// A tool call that must succeed; returns its JSON output.
fn ok(s: &mut McpServer, name: &str, args: Value) -> Value {
    let (err, text, _) = call(s, name, args.clone());
    assert!(!err, "{name} {args} failed: {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: not JSON ({e}): {text}"))
}

/// A tool call that must fail; returns the error text.
fn fails(s: &mut McpServer, name: &str, args: Value) -> String {
    let (err, text, _) = call(s, name, args.clone());
    assert!(err, "{name} {args} should fail, got {text}");
    text
}

#[test]
fn handshake_list_and_call_through_serve() {
    let root = temp_root("serve");
    let mut server = offline_server(&root);
    // A whole session as a client would send it, driven through `serve` with in-memory
    // pipes (exactly what the binary does with stdin/stdout).
    let input = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "spawn",
            "arguments": {"name": "Box", "components": {"Transform": {"translation": [1, 2, 3]}}}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "sampling/createMessage"}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\nnot json\n";
    let mut out = Vec::new();
    serve(Cursor::new(input), &mut out, &mut server).unwrap();
    let replies: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // 5 requests + 1 parse error; the notification gets no reply.
    assert_eq!(replies.len(), 6, "{replies:#?}");

    let init = &replies[0]["result"];
    assert_eq!(
        init["protocolVersion"], "2025-06-18",
        "echoes a known version"
    );
    assert!(init["capabilities"]["tools"].is_object());
    assert!(init["capabilities"]["resources"].is_object());
    assert!(init["capabilities"]["prompts"].is_object());
    assert!(
        init["instructions"]
            .as_str()
            .unwrap()
            .contains("lightgo://guide")
    );
    assert_eq!(init["serverInfo"]["name"], "lightgo-mcp");
    assert!(init["instructions"].as_str().unwrap().contains("status"));

    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for expected in [
        "status",
        "connect",
        "list_entities",
        "get_entity",
        "list_component_types",
        "describe_type",
        "spawn",
        "set_field",
        "set_component",
        "add_component",
        "remove_component",
        "despawn",
        "rename",
        "batch",
        "undo",
        "redo",
        "get_resource",
        "set_resource",
        "export_scene",
        "import_scene",
        "save_scene",
        "load_scene",
        "screenshot",
        "get_logs",
        "play",
        "pause",
        "step",
        "stop",
        "execute_command",
    ] {
        assert!(names.contains(&expected), "missing tool {expected}");
    }
    for t in tools {
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
        assert!(t["description"].as_str().unwrap().len() > 20, "{t}");
    }
    let set_field = tools.iter().find(|t| t["name"] == "set_field").unwrap();
    assert_eq!(
        set_field["inputSchema"]["required"],
        json!(["entity", "component", "path", "value"])
    );
    assert_eq!(set_field["annotations"]["readOnlyHint"], false);

    assert_eq!(replies[2]["result"]["isError"], false, "{}", replies[2]);
    let spawned: Value =
        serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        spawned,
        json!({"result": "spawned", "id": 1, "name": "Box"})
    );
    assert_eq!(replies[3]["result"], json!({}));
    assert_eq!(replies[4]["error"]["code"], -32601);
    assert_eq!(replies[5]["error"]["code"], -32700);
    assert!(replies[5]["id"].is_null());
}

#[test]
fn resources_list_and_read() {
    let root = temp_root("resources");
    let mut s = offline_server(&root);
    let list = rpc(&mut s, 1, "resources/list", json!({}));
    let uris: Vec<&str> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris,
        [
            "lightgo://guide",
            "lightgo://level-conventions",
            "lightgo://catalog"
        ]
    );
    let templates = rpc(&mut s, 2, "resources/templates/list", json!({}));
    assert_eq!(templates["result"]["resourceTemplates"], json!([]));

    let guide = rpc(
        &mut s,
        3,
        "resources/read",
        json!({"uri": "lightgo://guide"}),
    );
    let c = &guide["result"]["contents"][0];
    assert_eq!(c["uri"], "lightgo://guide");
    assert_eq!(c["mimeType"], "text/markdown");
    assert!(c["text"].as_str().unwrap().contains("## 4. Recipes"));
    let conv = rpc(
        &mut s,
        4,
        "resources/read",
        json!({"uri": "lightgo://level-conventions"}),
    );
    assert!(
        conv["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("floor_cube/0")
    );

    // The catalog is generated from the offline world's registry, with examples that
    // the tools accept as they are.
    ok(
        &mut s,
        "set_resource",
        json!({"resource": "MoveConfig", "path": "gravity", "value": 15}),
    );
    let cat = rpc(
        &mut s,
        5,
        "resources/read",
        json!({"uri": "lightgo://catalog"}),
    );
    let c = &cat["result"]["contents"][0];
    assert_eq!(c["mimeType"], "application/json");
    let cat: Value = serde_json::from_str(c["text"].as_str().unwrap()).unwrap();
    assert_eq!(cat["mode"], "offline");
    assert!(
        cat["meshes"]
            .as_array()
            .unwrap()
            .contains(&json!("crate_cube/0"))
    );
    let comps = cat["components"].as_array().unwrap();
    for name in ["Transform", "StaticMesh", "BoxCollider", "MaterialOverride"] {
        let entry = comps.iter().find(|c| c["name"] == name).unwrap();
        assert!(
            entry["schema"].is_object() && entry["default_value"].is_object(),
            "{entry}"
        );
        ok(
            &mut s,
            "spawn",
            json!({"name": format!("example_{name}"), "components": {name: entry["minimal_example"]}}),
        );
    }
    let mc = cat["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "MoveConfig")
        .unwrap();
    assert_eq!(mc["present"], true);
    assert_eq!(mc["default_value"]["gravity"], 15.0, "current value");

    let missing = rpc(
        &mut s,
        6,
        "resources/read",
        json!({"uri": "lightgo://nope"}),
    );
    assert_eq!(missing["error"]["code"], -32002);
    assert!(
        missing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("lightgo://guide")
    );
    let bad = rpc(&mut s, 7, "resources/read", json!({}));
    assert_eq!(bad["error"]["code"], -32602);
}

#[test]
fn prompts_list_and_get() {
    let root = temp_root("prompts");
    let mut s = offline_server(&root);
    let list = rpc(&mut s, 1, "prompts/list", json!({}));
    let prompts = list["result"]["prompts"].as_array().unwrap();
    let names: Vec<&str> = prompts
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["build_level", "inspect_and_fix", "tour_level"]);
    assert_eq!(prompts[0]["arguments"][0]["name"], "description");
    assert_eq!(prompts[0]["arguments"][0]["required"], true);
    assert_eq!(prompts[2]["arguments"], json!([]));

    let got = rpc(
        &mut s,
        2,
        "prompts/get",
        json!({"name": "build_level", "arguments": {"description": "a tower with a spiral staircase"}}),
    );
    let messages = got["result"]["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "user");
    let text = messages[0]["content"]["text"].as_str().unwrap();
    assert!(text.contains("a tower with a spiral staircase") && text.contains("save_scene"));
    // The conventions travel along as an embedded resource.
    assert_eq!(messages[1]["content"]["type"], "resource");
    assert_eq!(
        messages[1]["content"]["resource"]["uri"],
        "lightgo://level-conventions"
    );

    let fix = rpc(
        &mut s,
        3,
        "prompts/get",
        json!({"name": "inspect_and_fix", "arguments": {"problem": "I fall through the floor"}}),
    );
    assert!(
        fix["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("I fall through the floor")
    );
    let tour = rpc(&mut s, 4, "prompts/get", json!({"name": "tour_level"}));
    assert!(tour["result"]["messages"].as_array().unwrap().len() == 2);

    for (params, needle) in [
        (json!({"name": "build_level"}), "description"),
        (
            json!({"name": "build_level", "arguments": {"description": "  "}}),
            "description",
        ),
        (json!({"name": "nope"}), "build_level"),
    ] {
        let r = rpc(&mut s, 5, "prompts/get", params);
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert!(
            r["error"]["message"].as_str().unwrap().contains(needle),
            "{r}"
        );
    }
}

#[test]
fn offline_static_mesh_names_are_checked() {
    let root = temp_root("meshes");
    let mut s = offline_server(&root);
    let status = ok(&mut s, "status", json!({}));
    assert!(
        status["meshes"]
            .as_array()
            .unwrap()
            .contains(&json!("wall_cube/0"))
    );
    let err = fails(
        &mut s,
        "spawn",
        json!({"name": "Teapot", "components": {"StaticMesh": {"mesh": "teapot"}}}),
    );
    assert!(
        err.contains("rejected") && err.contains("crate_cube/0"),
        "{err}"
    );
    assert_eq!(ok(&mut s, "list_entities", json!({}))["count"], 0);
    ok(
        &mut s,
        "spawn",
        json!({"name": "Crate", "components": {"StaticMesh": {"mesh": "crate_cube/0"}}}),
    );
}

/// A scene with extra glTF mesh libraries: loading it offline makes their (prefixed)
/// meshes valid, `status` lists the libraries (a missing one as not loaded), and errors
/// list the library meshes.
#[test]
fn offline_mesh_libraries_from_a_scene() {
    let root = temp_root("libraries");
    std::fs::create_dir_all(root.join("assets/models")).unwrap();
    let level =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/levels/test_level.glb");
    std::fs::copy(&level, root.join("assets/models/boxes.glb")).unwrap();
    std::fs::write(
        root.join("scenes/libs.json"),
        json!({
            "format": "lightgo.scene", "version": 1,
            "entities": [{"id": 1, "name": "Box", "components": {"StaticMesh": {"mesh": "boxes/crate_cube/0"}}}],
            "mesh_libraries": ["assets/models/boxes.glb", "assets/models/missing.glb"]
        })
        .to_string(),
    )
    .unwrap();
    let mut s = offline_server(&root);
    ok(
        &mut s,
        "load_scene",
        json!({"path": "scenes/libs.json", "replace": true}),
    );
    let status = ok(&mut s, "status", json!({}));
    let libs = status["mesh_libraries"].as_array().unwrap();
    assert_eq!(libs.len(), 2, "{status}");
    assert_eq!(libs[0]["prefix"], "boxes/");
    assert_eq!(libs[0]["loaded"], true);
    assert_eq!(libs[1]["loaded"], false);
    assert!(
        status["meshes"]
            .as_array()
            .unwrap()
            .contains(&json!("boxes/wall_cube/0"))
    );
    ok(
        &mut s,
        "spawn",
        json!({"name": "Wall", "components": {"StaticMesh": {"mesh": "boxes/wall_cube/0"}}}),
    );
    let err = fails(
        &mut s,
        "spawn",
        json!({"name": "Bad", "components": {"StaticMesh": {"mesh": "boxes/teapot/0"}}}),
    );
    assert!(
        err.contains("boxes/crate_cube/0") && err.contains("NOT LOADED"),
        "{err}"
    );
    // Saving writes the library list back.
    ok(
        &mut s,
        "save_scene",
        json!({"path": "scenes/libs_again.json"}),
    );
    let again = std::fs::read_to_string(root.join("scenes/libs_again.json")).unwrap();
    assert!(again.contains("assets/models/missing.glb"), "{again}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn protocol_errors_and_unknown_versions() {
    let root = temp_root("proto");
    let mut s = offline_server(&root);
    let init = rpc(
        &mut s,
        1,
        "initialize",
        json!({"protocolVersion": "1999-01-01"}),
    );
    assert_eq!(init["result"]["protocolVersion"], mcp::PROTOCOL_VERSIONS[0]);
    let r = rpc(
        &mut s,
        2,
        "tools/call",
        json!({"name": "nope", "arguments": {}}),
    );
    assert_eq!(r["error"]["code"], -32602);
    let r = rpc(
        &mut s,
        3,
        "tools/call",
        json!({"name": "spawn", "arguments": 5}),
    );
    assert_eq!(r["error"]["code"], -32602);
    let r: Value = serde_json::from_str(&s.handle_line("[1, 2]").unwrap()).unwrap();
    assert_eq!(r["error"]["code"], -32600);
    // A response object (no method, no id) is ignored.
    assert!(
        s.handle_line(r#"{"jsonrpc": "2.0", "result": {}}"#)
            .is_none()
    );
}

#[test]
fn offline_world_tools_with_undo_and_helpful_errors() {
    let root = temp_root("offline");
    let mut s = offline_server(&root);
    let status = ok(&mut s, "status", json!({}));
    assert_eq!(status["mode"], "offline");
    assert!(status["note"].as_str().unwrap().contains("headless_host"));

    ok(
        &mut s,
        "spawn",
        json!({"name": "Crate", "components": {"Transform": {}}}),
    );
    ok(
        &mut s,
        "set_field",
        json!({"entity": "Crate", "component": "Transform", "path": "rotation",
               "value": {"yaw_pitch_roll_deg": [90, 0, 0]}}),
    );
    let e = ok(&mut s, "get_entity", json!({"entity": "Crate"}));
    assert_eq!(
        e["entity"]["values"]["Transform"]["rotation"]["euler_deg"],
        json!([90.0, 0.0, 0.0])
    );
    ok(&mut s, "undo", json!({}));
    let e = ok(&mut s, "get_entity", json!({"entity": 1}));
    assert_eq!(e["entity"]["values"]["Transform"]["rotation"]["w"], 1.0);

    // Resources and the generic tool.
    ok(
        &mut s,
        "set_resource",
        json!({"resource": "MoveConfig", "path": "gravity", "value": 12}),
    );
    let g = ok(
        &mut s,
        "execute_command",
        json!({"command": {"op": "get_resource", "resource": "MoveConfig", "path": "gravity"}}),
    );
    assert_eq!(g["value"], 12.0);
    let b = ok(
        &mut s,
        "batch",
        json!({"commands": [{"op": "spawn", "name": "A"}, {"op": "spawn", "name": "B"}]}),
    );
    assert_eq!(b["results"].as_array().unwrap().len(), 2);

    let err = fails(&mut s, "get_entity", json!({"entity": "Crat"}));
    assert!(
        err.contains("entity_not_found") && err.contains("did you mean `Crate`"),
        "{err}"
    );
    let err = fails(
        &mut s,
        "set_field",
        json!({"entity": "Crate", "component": "Camera", "path": "fov_y", "value": 1}),
    );
    assert!(err.contains("add_component"), "{err}");
    let err = fails(&mut s, "execute_command", json!({"command": "list"}));
    assert!(err.contains("invalid_arguments"), "{err}");

    // App tools need a live app, and say how to get one.
    for tool in ["screenshot", "get_logs", "play", "pause", "step", "stop"] {
        let err = fails(&mut s, tool, json!({}));
        assert!(err.contains("no live app connected"), "{tool}: {err}");
        assert!(err.contains("headless_host"), "{tool}: {err}");
    }
    let err = fails(&mut s, "connect", json!({"port": 1}));
    assert!(
        err.contains("not_connected") && err.contains("127.0.0.1:1"),
        "{err}"
    );
}

#[test]
fn offline_scene_save_load_and_path_allowlist() {
    let root = temp_root("scenes");
    let mut s = offline_server(&root);
    ok(
        &mut s,
        "spawn",
        json!({"name": "Crate", "components": {"Transform": {"translation": [1, 2, 3]}}}),
    );
    ok(&mut s, "spawn", json!({"name": "Lamp"}));

    let saved = ok(&mut s, "save_scene", json!({"path": "scenes/test.json"}));
    assert_eq!(saved["entities"], 2);
    let text = std::fs::read_to_string(root.join("scenes/test.json")).unwrap();
    assert!(text.contains("\"lightgo.scene\"") && !text.contains("euler_deg"));

    // Replace: a fresh world with the file's entities and ids.
    ok(&mut s, "despawn", json!({"entity": "Lamp"}));
    ok(&mut s, "spawn", json!({"name": "Extra"}));
    let loaded = ok(
        &mut s,
        "load_scene",
        json!({"path": "scenes/test.json", "replace": true}),
    );
    assert_eq!(loaded["replaced"], true);
    let list = ok(&mut s, "list_entities", json!({}));
    let names: Vec<&str> = list["entities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Crate", "Lamp"]);
    assert!(fails(&mut s, "undo", json!({})).contains("nothing_to_undo"));

    // Add (merge): ids taken -> clear error; fresh ids -> works, one undo removes all.
    let err = fails(&mut s, "load_scene", json!({"path": "scenes/test.json"}));
    assert!(err.contains("already exists"), "{err}");
    let err = fails(
        &mut s,
        "load_scene",
        json!({"path": "scenes/test.json", "keep_ids": false}),
    );
    assert!(
        err.contains("name_taken") || err.contains("already used"),
        "{err}"
    );

    // Path allowlist: every escape is refused before any file is touched.
    for bad in [
        "../outside.json",
        "scenes/../src/x.json",
        "/etc/passwd.json",
        "/tmp/x.json",
        "src/main.json",
        "scenes/notes.txt",
        "Cargo.toml",
    ] {
        let err = fails(&mut s, "save_scene", json!({"path": bad}));
        assert!(err.contains("path_not_allowed"), "{bad}: {err}");
        let err = fails(&mut s, "load_scene", json!({"path": bad}));
        assert!(err.contains("path_not_allowed"), "{bad}: {err}");
    }
    assert!(!root.join("src/main.json").exists());
    let err = fails(&mut s, "load_scene", json!({"path": "scenes/missing.json"}));
    assert!(err.contains("scenes/missing.json"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn malformed_messages_never_panic() {
    let root = temp_root("fuzz");
    let mut s = offline_server(&root);
    let mut x: u64 = 0x1234_5678_9ABC_DEF0;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let pieces = [
        "{",
        "}",
        "[",
        "]",
        "\"jsonrpc\"",
        ":",
        ",",
        "\"2.0\"",
        "\"id\"",
        "1",
        "null",
        "\"method\"",
        "\"tools/call\"",
        "\"initialize\"",
        "\"params\"",
        "\"name\"",
        "\"arguments\"",
        "\"spawn\"",
        "\"set_field\"",
        "\"load_scene\"",
        "\"path\"",
        "\"../x\"",
        "{}",
        "[]",
        "\"é\"",
        "1e999",
        "-0",
        "true",
    ];
    for _ in 0..5000 {
        let n = (rnd() % 24) as usize;
        let line: String = (0..n)
            .map(|_| pieces[(rnd() % pieces.len() as u64) as usize])
            .collect();
        let _ = s.handle_line(&line);
    }
    // Well-formed requests with random tool names/arguments.
    let tools = [
        "spawn",
        "set_field",
        "load_scene",
        "save_scene",
        "step",
        "batch",
        "rename",
    ];
    for i in 0..2000 {
        let name = tools[(rnd() % tools.len() as u64) as usize];
        let arg = match rnd() % 4 {
            0 => json!({"path": "scenes/../../x"}),
            1 => json!({"entity": rnd(), "value": [1, "x", null]}),
            2 => json!({"commands": [{"op": name}], "name": ""}),
            _ => json!({"ticks": -1, "component": "Transform", "path": "]["}),
        };
        let r = rpc(
            &mut s,
            i,
            "tools/call",
            json!({"name": name, "arguments": arg}),
        );
        assert!(r.get("result").is_some() || r.get("error").is_some());
    }
    assert_eq!(ok(&mut s, "status", json!({}))["mode"], "offline");
}

/// The demo host on its own thread; joining returns the App so the test can inspect the
/// host's world directly.
struct Host {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<App>>,
}

impl Host {
    fn start() -> Self {
        let mut config = RemoteConfig::new("headless_host");
        config.port = 0;
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut endpoint = RemoteEndpoint::start(config).unwrap();
            tx.send(endpoint.local_addr()).unwrap();
            let mut app = demo_app(64);
            let mut host = DemoHost::default();
            run_loop(&mut app, &mut endpoint, &mut host, 240, || {
                stop2.load(Ordering::Relaxed)
            });
            app
        });
        Self {
            addr: rx.recv().unwrap(),
            stop,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> App {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap()
    }
}

#[test]
fn live_mode_against_the_headless_host() {
    let host = Host::start();
    let root = temp_root("live");
    let mut s = McpServer::new(ServerConfig {
        port: host.addr.port(),
        token: None,
        scene_paths: ScenePaths::new(&root),
        auto_connect: true,
    });
    assert!(s.is_live(), "auto-connects at startup");
    let status = ok(&mut s, "status", json!({}));
    assert_eq!(status["mode"], "live");
    assert_eq!(status["app"], "headless_host");
    assert_eq!(status["status"]["mode"], "headless demo");

    let list = ok(
        &mut s,
        "list_entities",
        json!({"filter": {"name_contains": "a"}}),
    );
    assert!(list["count"].as_u64().unwrap() >= 3, "{list}"); // Crate, Lamp, Player1

    // set_field changes the *host's* world: check through a second, independent client.
    ok(
        &mut s,
        "set_field",
        json!({"entity": "Crate", "component": "Transform", "path": "translation.y", "value": 3.25}),
    );
    let mut other = RemoteClient::connect(host.addr, None, Duration::from_secs(5)).unwrap();
    let get_y = |c: &mut RemoteClient| {
        c.call(
            "execute",
            json!({"command": {"op": "get_field", "entity": "Crate", "component": "Transform", "path": "translation.y"}}),
            Duration::from_secs(5),
        )
        .unwrap()["value"]
            .clone()
    };
    assert_eq!(get_y(&mut other), 3.25);
    ok(&mut s, "undo", json!({}));
    assert_eq!(get_y(&mut other), 0.5);

    // Pause / step / play.
    ok(&mut s, "pause", json!({}));
    std::thread::sleep(Duration::from_millis(50));
    let tick = |s: &mut McpServer| {
        ok(s, "status", json!({}))["status"]["tick"]
            .as_u64()
            .unwrap()
    };
    let t0 = tick(&mut s);
    ok(&mut s, "step", json!({"ticks": 5}));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(tick(&mut s), t0 + 5);
    ok(&mut s, "play", json!({}));
    // Stop: the demo host has no play mode and pauses instead (the editor leaves play).
    let r = ok(&mut s, "stop", json!({}));
    assert_eq!(r["stopped"], true, "{r}");
    assert_eq!(ok(&mut s, "status", json!({}))["status"]["paused"], true);
    ok(&mut s, "play", json!({}));

    // Screenshot: MCP image content with a valid PNG.
    let (err, _, result) = call(&mut s, "screenshot", json!({}));
    assert!(!err, "{result}");
    let image = &result["content"][0];
    assert_eq!(image["type"], "image");
    assert_eq!(image["mimeType"], "image/png");
    let png = base64::decode(image["data"].as_str().unwrap()).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let decoded = image::load_from_memory(&png).unwrap();
    assert_eq!(decoded.width(), 64);

    // The catalog in live mode comes from the host's own type list.
    let cat = rpc(
        &mut s,
        7,
        "resources/read",
        json!({"uri": "lightgo://catalog"}),
    );
    let cat: Value =
        serde_json::from_str(cat["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(cat["mode"], "live");
    let transform = cat["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "Transform")
        .unwrap();
    assert_eq!(transform["minimal_example"], json!({}));
    assert_eq!(transform["default_value"]["scale"]["x"], 1.0);

    // Logs come from the host's ring buffer.
    let logs = ok(&mut s, "get_logs", json!({"lines": 5}));
    assert!(logs["lines"].is_array(), "{logs}");

    // Scenes: save from the live app (file written by the MCP process, allowlist applies),
    // replace is refused live.
    let saved = ok(&mut s, "save_scene", json!({"path": "scenes/live.json"}));
    assert!(saved["entities"].as_u64().unwrap() >= 5);
    let err = fails(
        &mut s,
        "load_scene",
        json!({"path": "scenes/live.json", "replace": true}),
    );
    assert!(err.contains("not_supported_live"), "{err}");

    // Edit again, then verify on the host's World itself after stopping it.
    ok(
        &mut s,
        "set_field",
        json!({"entity": "Lamp", "component": "Transform", "path": "translation.x", "value": -7}),
    );
    ok(&mut s, "disconnect", json!({}));
    assert_eq!(ok(&mut s, "status", json!({}))["mode"], "offline");
    drop(other);
    let app = host.finish();
    let world = app.world();
    let lamp = lg_command::identity::find_by_name(world, "Lamp")[0];
    assert_eq!(world.get::<Transform>(lamp).unwrap().translation.x, -7.0);
    let crate_e = lg_command::identity::find_by_name(world, "Crate")[0];
    assert_eq!(world.get::<Transform>(crate_e).unwrap().translation.y, 0.5);

    // The app is gone: tools report it and fall back to offline.
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lost_connection_falls_back_to_offline() {
    let host = Host::start();
    let root = temp_root("lost");
    let mut s = McpServer::new(ServerConfig {
        port: host.addr.port(),
        token: None,
        scene_paths: ScenePaths::new(&root),
        auto_connect: true,
    });
    assert!(s.is_live());
    let _app = host.finish();
    let err = fails(&mut s, "list_entities", json!({}));
    assert!(
        err.contains("connection_lost") && err.contains("offline"),
        "{err}"
    );
    assert!(!s.is_live());
    assert_eq!(ok(&mut s, "list_entities", json!({}))["count"], 0);
}

/// The prefab tools offline: build a prefab, instance it, override a field, edit the
/// prefab through another instance, and check the result (files, overrides, undo).
#[test]
fn prefab_tools_build_instance_override_and_edit() {
    let root = temp_root("prefabs");
    let mut s = offline_server(&root);
    ok(
        &mut s,
        "spawn",
        json!({"name": "post", "components": {
            "Transform": {"translation": [0, 1, 0], "scale": [0.3, 2, 0.3]},
            "StaticMesh": {"mesh": "crate_cube/0"}, "BoxCollider": {}}}),
    );
    ok(
        &mut s,
        "create_prefab_from_entities",
        json!({"entities": ["post"], "path": "prefabs/post.prefab.json"}),
    );
    assert!(root.join("prefabs/post.prefab.json").is_file());
    let placed = ok(
        &mut s,
        "instantiate_prefab",
        json!({"prefab": "prefabs/post.prefab.json", "transform": {"translation": [5, 1, 0]}}),
    );
    assert_eq!(placed["name"], "post_1", "{placed}");
    // Override one field of the second instance (the root's Transform is its placement,
    // not an override: use another component).
    ok(
        &mut s,
        "set_field",
        json!({"entity": "post_1", "component": "BoxCollider", "path": "half_extents.y", "value": 0.25}),
    );
    let inst = ok(&mut s, "get_instance", json!({"entity": "post_1"}));
    let overrides = inst["instance"]["overrides"].as_array().unwrap();
    assert_eq!(overrides.len(), 1, "{inst}");
    // Vectors are overridden as a whole (x, y, z belong together).
    assert_eq!(overrides[0]["path"], "half_extents");
    // Edit the prefab through the first instance: the second keeps its override.
    ok(
        &mut s,
        "set_field",
        json!({"entity": "post", "component": "StaticMesh", "path": "mesh", "value": "wall_cube/0"}),
    );
    ok(
        &mut s,
        "apply_overrides_to_prefab",
        json!({"entity": "post"}),
    );
    let field = |s: &mut McpServer, e: &str, c: &str, p: &str| {
        ok(
            s,
            "get_field",
            json!({"entity": e, "component": c, "path": p}),
        )["value"]
            .clone()
    };
    assert_eq!(field(&mut s, "post_1", "StaticMesh", "mesh"), "wall_cube/0");
    assert_eq!(
        field(&mut s, "post_1", "BoxCollider", "half_extents.y"),
        0.25
    );
    let file = std::fs::read_to_string(root.join("prefabs/post.prefab.json")).unwrap();
    assert!(file.contains("wall_cube/0"), "{file}");
    let list = ok(&mut s, "list_prefabs", json!({}));
    assert_eq!(
        list["prefabs"][0]["path"], "prefabs/post.prefab.json",
        "{list}"
    );
    assert_eq!(list["prefabs"][0]["instances"], 2);
    // Revert the override, then undo the revert.
    ok(
        &mut s,
        "revert_override",
        json!({"entity": "post_1", "component": "BoxCollider", "path": "half_extents"}),
    );
    assert_eq!(
        field(&mut s, "post_1", "BoxCollider", "half_extents.y"),
        0.5
    );
    ok(&mut s, "undo", json!({}));
    assert_eq!(
        field(&mut s, "post_1", "BoxCollider", "half_extents.y"),
        0.25
    );
    // Saved scenes hold instances; unpacking makes plain entities.
    let saved = ok(&mut s, "save_scene", json!({"path": "scenes/posts.json"}));
    assert_eq!(saved["prefab_instances"], 2, "{saved}");
    ok(&mut s, "unpack_prefab", json!({"entity": "post_1"}));
    let saved = ok(&mut s, "save_scene", json!({"path": "scenes/posts.json"}));
    assert_eq!(saved["prefab_instances"], 1, "{saved}");
    let err = fails(
        &mut s,
        "get_prefab",
        json!({"path": "prefabs/nope.prefab.json"}),
    );
    assert!(err.contains("nope"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn game_data_files_are_read_validated_and_written() {
    let root = temp_root("game_data");
    let mut s = offline_server(&root);
    // No file yet: the engine defaults, with a schema.
    let w = ok(&mut s, "get_game_data", json!({"kind": "weapons"}));
    assert_eq!(w["exists"], false);
    assert_eq!(w["file"], "weapons.json");
    assert_eq!(w["data"]["weapons"][0]["name"], "rifle");
    assert!(w["schema"].is_object());

    // Make the rifle hit harder and write it.
    let mut data = w["data"].clone();
    data["weapons"][0]["damage"] = json!(40.0);
    let r = ok(
        &mut s,
        "set_game_data",
        json!({"kind": "weapons", "data": data}),
    );
    assert_eq!(r["written"], true);
    let text = std::fs::read_to_string(root.join("weapons.json")).unwrap();
    let table = lg_engine::combat::WeaponTable::from_json(&text).unwrap();
    assert_eq!(table.weapons[0].damage, 40.0);

    // Invalid: nothing written, the error says why.
    let mut bad = data.clone();
    bad["weapons"][0]["fire_interval_ticks"] = json!(0);
    let e = fails(
        &mut s,
        "set_game_data",
        json!({"kind": "weapons", "data": bad}),
    );
    assert!(e.contains("fire_interval"), "{e}");
    assert_eq!(
        std::fs::read_to_string(root.join("weapons.json")).unwrap(),
        text
    );

    // Mode: partial data gets the defaults; out-of-range teams are refused.
    let r = ok(
        &mut s,
        "set_game_data",
        json!({"kind": "mode", "data": {"score_limit": 5, "teams": 2}}),
    );
    assert_eq!(r["data"]["score_limit"], 5);
    assert_eq!(r["data"]["warmup_ticks"], 640);
    fails(
        &mut s,
        "set_game_data",
        json!({"kind": "mode", "data": {"teams": 9}}),
    );
    let m = ok(&mut s, "get_game_data", json!({"kind": "mode"}));
    assert_eq!(m["exists"], true);
    assert_eq!(m["data"]["teams"], 2);
    // Paths stay in the project.
    fails(
        &mut s,
        "get_game_data",
        json!({"kind": "mode", "file": "../mode.json"}),
    );
    fails(&mut s, "get_game_data", json!({"kind": "rockets"}));
    let _ = std::fs::remove_dir_all(&root);
}

/// `package_game` is a background job polled with `package_status`. Here the folder is
/// not a Cargo project, so the job fails quickly with a readable error (a real build is
/// covered by lg_package's tests and `lightgo package`).
#[test]
fn package_game_runs_as_a_job() {
    let root = temp_root("package");
    let mut s = offline_server(&root);
    assert!(fails(&mut s, "package_status", json!({})).contains("no such job"));
    assert!(fails(&mut s, "package_game", json!({"target": "amiga"})).contains("target"));
    assert!(fails(&mut s, "package_game", json!({"out": "../elsewhere"})).contains("inside"));
    let started = ok(&mut s, "package_game", json!({"server": true}));
    assert_eq!(started["job"], 1);
    assert_eq!(started["state"], "running");
    let st = ok(&mut s, "package_status", json!({"job": 1, "wait_secs": 30}));
    assert_eq!(st["state"], "failed", "{st}");
    assert!(
        st["error"].as_str().unwrap().contains("cargo metadata"),
        "{st}"
    );
    assert!(
        st["log_tail"][0]
            .as_str()
            .unwrap()
            .starts_with("== Reading the project")
    );
}
