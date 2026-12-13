//! End-to-end tests of the endpoint over real loopback TCP.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use lg_ecs::World;
use lg_remote::demo::{DemoHost, demo_app, run_loop};
use lg_remote::{ClientError, NoHooks, RemoteClient, RemoteConfig, RemoteEndpoint, base64};
use serde_json::{Value, json};

const T: Duration = Duration::from_secs(10);

/// The demo app on its own thread (64 Hz, endpoint on a free port), like a real app.
struct Host {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Host {
    fn start(token: Option<&str>) -> Self {
        let mut config = RemoteConfig::new("test_host");
        config.port = 0;
        config.token = token.map(str::to_owned);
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
        });
        Self {
            addr: rx.recv().unwrap(),
            stop,
            thread: Some(thread),
        }
    }

    fn client(&self) -> RemoteClient {
        RemoteClient::connect(self.addr, None, T).unwrap()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn exec(c: &mut RemoteClient, cmd: Value) -> Result<Value, ClientError> {
    c.call("execute", json!({"command": cmd}), T)
}

#[test]
fn execute_status_undo_over_tcp() {
    let host = Host::start(None);
    let mut c = host.client();
    assert_eq!(c.app(), "test_host");

    let status = c.call("status", json!({}), T).unwrap();
    assert_eq!(status["app"], "test_host");
    assert_eq!(status["mode"], "headless demo");
    assert!(status["tick"].as_u64().is_some(), "{status}");

    let list = exec(&mut c, json!({"op": "list_entities"})).unwrap();
    assert_eq!(list["count"], 5, "{list}");

    exec(
        &mut c,
        json!({"op": "set_field", "entity": "Crate", "component": "Transform",
               "path": "translation.y", "value": 7.5}),
    )
    .unwrap();
    let y = exec(
        &mut c,
        json!({"op": "get_field", "entity": "Crate", "component": "Transform", "path": "translation.y"}),
    )
    .unwrap();
    assert_eq!(y["value"], 7.5);
    exec(&mut c, json!({"op": "undo"})).unwrap();
    let y = exec(
        &mut c,
        json!({"op": "get_field", "entity": "Crate", "component": "Transform", "path": "translation.y"}),
    )
    .unwrap();
    assert_eq!(y["value"], 0.5);

    // Command errors come back as remote errors with the Command API's kind.
    let Err(ClientError::Remote(e)) = exec(&mut c, json!({"op": "get_entity", "entity": "Crat"}))
    else {
        panic!()
    };
    assert_eq!(e.kind, "entity_not_found");
    assert!(e.message.contains("did you mean `Crate`"), "{e}");

    // Resources over the wire.
    let g = exec(
        &mut c,
        json!({"op": "get_resource", "resource": "MoveConfig", "path": "gravity"}),
    )
    .unwrap();
    assert_eq!(g["value"], 20.0);
}

#[test]
fn token_is_checked_on_connect() {
    let host = Host::start(Some("s3cret"));
    let Err(ClientError::Remote(e)) = RemoteClient::connect(host.addr, None, T) else {
        panic!("no token must be rejected")
    };
    assert_eq!(e.kind, "unauthorized");
    let Err(ClientError::Remote(e)) = RemoteClient::connect(host.addr, Some("wrong"), T) else {
        panic!("a wrong token must be rejected")
    };
    assert_eq!(e.kind, "unauthorized");

    // A raw client that skips hello is cut off after the error.
    let mut raw = TcpStream::connect(host.addr).unwrap();
    raw.write_all(b"{\"id\": 1, \"method\": \"status\"}\n")
        .unwrap();
    let mut lines = BufReader::new(raw.try_clone().unwrap()).lines();
    let reply: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(reply["error"]["kind"], "unauthorized");
    assert!(lines.next().is_none(), "connection closed");

    let mut c = RemoteClient::connect(host.addr, Some("s3cret"), T).unwrap();
    assert!(c.call("status", json!({}), T).is_ok());
}

/// Requests run in arrival order; pipelined requests from two clients get their own
/// replies, matched by id.
#[test]
fn pump_runs_in_order_and_routes_replies() {
    let mut config = RemoteConfig::new("order");
    config.port = 0;
    config.max_requests_per_pump = 2;
    let mut endpoint = RemoteEndpoint::start(config).unwrap();
    let mut world = World::new();
    lg_engine::reflect::register_world_types(&mut world);

    let mut a = TcpStream::connect(endpoint.local_addr()).unwrap();
    let mut b = TcpStream::connect(endpoint.local_addr()).unwrap();
    // Pipelined: A spawns X, B renames X to Y, A reads Y. Only correct in this order.
    a.write_all(
        br#"{"id": "a1", "method": "execute", "params": {"command": {"op": "spawn", "name": "X"}}}
"#,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    b.write_all(br#"{"id": 1, "method": "execute", "params": {"command": {"op": "rename", "entity": "X", "name": "Y"}}}
"#).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    a.write_all(br#"{"id": "a2", "method": "execute", "params": {"command": {"op": "get_entity", "entity": "Y"}}}
"#).unwrap();
    std::thread::sleep(Duration::from_millis(200));

    // At most 2 per pump: the third waits for the next frame.
    assert_eq!(endpoint.pump(&mut world, &mut NoHooks), 2);
    assert_eq!(endpoint.pump(&mut world, &mut NoHooks), 1);
    assert_eq!(endpoint.pump(&mut world, &mut NoHooks), 0);

    let read = |s: &TcpStream| {
        s.set_read_timeout(Some(T)).unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    // A has two replies queued: read both through one reader (a second BufReader could
    // lose bytes the first one already buffered).
    let mut ra = BufReader::new(a.try_clone().unwrap());
    let mut line = String::new();
    ra.read_line(&mut line).unwrap();
    let r1: Value = serde_json::from_str(&line).unwrap();
    line.clear();
    ra.read_line(&mut line).unwrap();
    let r2: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(r1["id"], "a1");
    assert_eq!(r1["result"]["result"], "spawned");
    assert_eq!(r2["id"], "a2");
    assert_eq!(r2["result"]["entity"]["name"], "Y", "{r2}");
    let rb = read(&b);
    assert_eq!(rb["id"], 1);
    assert_eq!(rb["result"]["result"], "done");
    assert_eq!(endpoint.client_count(), 2);
}

#[test]
fn play_pause_step_screenshot_and_logs() {
    lg_core::log_init::init();
    let host = Host::start(None);
    let mut c = host.client();

    c.call("pause", json!({}), T).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let t0 = c.call("status", json!({}), T).unwrap()["tick"]
        .as_u64()
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let t1 = c.call("status", json!({}), T).unwrap()["tick"]
        .as_u64()
        .unwrap();
    assert_eq!(t0, t1, "paused: no ticks");

    c.call("step", json!({"ticks": 10}), T).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let t2 = c.call("status", json!({}), T).unwrap()["tick"]
        .as_u64()
        .unwrap();
    assert_eq!(t2, t0 + 10);
    let Err(ClientError::Remote(e)) = c.call("step", json!({"ticks": 0}), T) else {
        panic!()
    };
    assert_eq!(e.kind, "invalid_params");

    c.call("play", json!({}), T).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let t3 = c.call("status", json!({}), T).unwrap()["tick"]
        .as_u64()
        .unwrap();
    assert!(t3 > t2, "playing again");
    let Err(ClientError::Remote(e)) = c.call("step", json!({"ticks": 1}), T) else {
        panic!()
    };
    assert_eq!(e.kind, "not_paused");

    // Stop: the demo has no play mode, so it pauses (the editor leaves play mode).
    let r = c.call("stop", json!({}), T).unwrap();
    assert_eq!(r["stopped"], true, "{r}");
    let s = c.call("status", json!({}), T).unwrap();
    assert_eq!(s["paused"], true, "{s}");
    c.call("play", json!({}), T).unwrap();

    // Screenshot: answered a frame later, valid PNG.
    let shot = c.call("screenshot", json!({}), T).unwrap();
    assert_eq!(shot["mime"], "image/png");
    let png = base64::decode(shot["data_base64"].as_str().unwrap()).unwrap();
    let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();
    assert_eq!((img.width(), img.height()), (64, 64));

    // Logs: the endpoint's own startup line is in the ring buffer.
    log::warn!(target: "lg_remote_test", "hello from the test");
    let logs = c
        .call(
            "logs",
            json!({"target": "lg_remote_test", "level": "warn", "lines": 5}),
            T,
        )
        .unwrap();
    let lines = logs["lines"].as_array().unwrap();
    assert_eq!(
        lines.last().unwrap()["message"],
        "hello from the test",
        "{logs}"
    );
    let Err(ClientError::Remote(e)) = c.call("logs", json!({"level": "loud"}), T) else {
        panic!()
    };
    assert!(e.message.contains("unknown level"), "{e}");
}

/// Tiny deterministic PRNG (xorshift64*): reproducible fuzzing without a dependency.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const WORDS: &[&str] = &[
    "op",
    "entity",
    "component",
    "path",
    "value",
    "name",
    "id",
    "components",
    "commands",
    "filter",
    "scene",
    "resource",
    "Transform",
    "Camera",
    "MoveConfig",
    "Crate",
    "translation.x",
    "rotation",
    "yaw_pitch_roll_deg",
    "euler_deg",
    "spawn",
    "despawn",
    "set_field",
    "batch",
    "undo",
    "redo",
    "import_scene",
    "list_entities",
    "where",
    "with",
    "keep_ids",
    "",
    "é",
    "translation[0]",
    "]]",
    "..",
    "x",
    "set_resource",
    "get_resource",
    "rename",
];

/// A random JSON value biased toward command-shaped objects.
fn random_json(r: &mut Rng, depth: u32) -> Value {
    match if depth > 3 { r.below(5) } else { r.below(9) } {
        0 => Value::Null,
        1 => json!(r.below(2) == 0),
        2 => json!(r.next() as i64),
        3 => json!(f64::from_bits(r.next()).clamp(-1e300, 1e300)),
        4 => json!(r.pick(WORDS)),
        5 | 6 => {
            let mut m = serde_json::Map::new();
            if r.below(3) > 0 {
                m.insert("op".into(), json!(r.pick(WORDS)));
            }
            for _ in 0..r.below(5) {
                m.insert(r.pick(WORDS).into(), random_json(r, depth + 1));
            }
            Value::Object(m)
        }
        _ => Value::Array((0..r.below(4)).map(|_| random_json(r, depth + 1)).collect()),
    }
}

/// Garbage in, errors out, never a panic: random commands straight into the executor.
#[test]
fn fuzz_commands_never_panic() {
    let mut app = demo_app(64);
    let mut history = lg_command::History::new();
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let mut ok = 0;
    for _ in 0..20_000 {
        let cmd = random_json(&mut r, 0);
        if history.execute_value(app.world_mut(), &cmd).is_ok() {
            ok += 1;
        }
    }
    // Some random commands are valid (queries, undo...): the fuzzer reaches real code.
    assert!(ok > 0);
}

/// Garbage on the socket: invalid UTF-8, broken JSON, wrong shapes, huge lines. Every
/// line gets an error reply and the endpoint keeps serving.
#[test]
fn fuzz_wire_never_panics() {
    let host = Host::start(None);
    let mut raw = TcpStream::connect(host.addr).unwrap();
    raw.set_read_timeout(Some(T)).unwrap();
    let mut reader = BufReader::new(raw.try_clone().unwrap());
    let mut r = Rng(42);
    let mut sent = 0;
    for i in 0..400 {
        let line: Vec<u8> = match i % 5 {
            0 => (0..r.below(200))
                .map(|_| r.next() as u8)
                .filter(|b| *b != b'\n')
                .collect(),
            1 => {
                let mut s = json!({"id": i, "method": r.pick(&["execute", "status", "step", "logs", "nope", "hello", "é"]),
                                   "params": random_json(&mut r, 0)}).to_string().into_bytes();
                s.truncate(r.below(s.len() + 1)); // often cut mid-JSON
                s
            }
            2 => {
                json!({"id": i, "method": "execute", "params": {"command": random_json(&mut r, 0)}})
                    .to_string()
                    .into_bytes()
            }
            3 => random_json(&mut r, 0).to_string().into_bytes(),
            _ => json!({"id": i, "method": "step", "params": {"ticks": random_json(&mut r, 2)}})
                .to_string()
                .into_bytes(),
        };
        if String::from_utf8_lossy(&line).trim().is_empty() {
            continue; // blank lines are skipped without a reply
        }
        raw.write_all(&line).unwrap();
        raw.write_all(b"\n").unwrap();
        sent += 1;
    }
    for _ in 0..sent {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).expect("every reply is valid JSON");
        assert!(v.get("result").is_some() || v.get("error").is_some(), "{v}");
    }
    // Still alive and correct.
    let mut c = host.client();
    assert_eq!(c.call("status", json!({}), T).unwrap()["app"], "test_host");

    // An oversized line closes that connection with an error, nothing else.
    let mut big = TcpStream::connect(host.addr).unwrap();
    big.set_read_timeout(Some(T)).unwrap();
    let chunk = vec![b'x'; 1 << 20];
    for _ in 0..17 {
        if big.write_all(&chunk).is_err() {
            break; // the endpoint already closed it
        }
    }
    let mut line = String::new();
    let _ = BufReader::new(big).read_line(&mut line);
    if !line.is_empty() {
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["error"]["kind"], "invalid_request");
    }
    assert!(c.call("status", json!({}), T).is_ok());
}

/// A host with the two command gates: `read_only` refuses everything that changes the
/// world (like the client in online play); otherwise no entity may be named "Forbidden"
/// (a stand-in for app rules such as "StaticMesh must name a loaded mesh").
struct GateHost {
    read_only: bool,
}

impl lg_remote::RemoteHost for GateHost {
    fn check_command(
        &mut self,
        command: &lg_command::Command,
    ) -> Result<(), lg_remote::RemoteError> {
        if self.read_only && command.changes_world() {
            return Err(lg_remote::RemoteError::new(
                "read_only",
                format!(
                    "{} refused: world is server-authoritative in online mode",
                    command.op()
                ),
            ));
        }
        Ok(())
    }

    fn validate_world(&mut self, world: &World) -> Result<(), String> {
        if lg_command::identity::find_by_name(world, "Forbidden").is_empty() {
            Ok(())
        } else {
            Err("the name Forbidden is reserved".into())
        }
    }
}

/// Run `host` against a fresh registered world on a pump thread; returns a connected
/// client and a guard that stops the thread.
fn gate_host(read_only: bool) -> (RemoteClient, Arc<AtomicBool>, JoinHandle<()>) {
    let mut config = RemoteConfig::new("gate");
    config.port = 0;
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut endpoint = RemoteEndpoint::start(config).unwrap();
        tx.send(endpoint.local_addr()).unwrap();
        let mut world = World::new();
        lg_engine::reflect::register_world_types(&mut world);
        world.spawn((
            lg_command::Name("Crate".into()),
            lg_math::Transform::IDENTITY,
        ));
        let mut host = GateHost { read_only };
        while !stop2.load(Ordering::Relaxed) {
            endpoint.pump(&mut world, &mut host);
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let addr = rx.recv().unwrap();
    (RemoteClient::connect(addr, None, T).unwrap(), stop, thread)
}

#[test]
fn read_only_host_refuses_mutations_but_answers_queries() {
    let (mut c, stop, thread) = gate_host(true);
    let listed = exec(&mut c, json!({"op": "list_entities"})).unwrap();
    assert_eq!(listed["count"], 1);
    for cmd in [
        json!({"op": "set_field", "entity": "Crate", "component": "Transform", "path": "translation.y", "value": 2}),
        json!({"op": "spawn", "name": "X"}),
        json!({"op": "undo"}),
    ] {
        match exec(&mut c, cmd.clone()) {
            Err(ClientError::Remote(e)) => {
                assert_eq!(e.kind, "read_only", "{cmd}");
                assert!(e.message.contains("server-authoritative"), "{}", e.message);
            }
            other => panic!("expected read_only for {cmd}, got {other:?}"),
        }
    }
    // Nothing changed.
    let crate_ = exec(&mut c, json!({"op": "get_field", "entity": "Crate", "component": "Transform", "path": "translation.y"})).unwrap();
    assert_eq!(crate_["value"], 0.0);
    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();
}

#[test]
fn validate_world_rolls_back_rejected_edits() {
    let (mut c, stop, thread) = gate_host(false);
    match exec(
        &mut c,
        json!({"op": "rename", "entity": "Crate", "name": "Forbidden"}),
    ) {
        Err(ClientError::Remote(e)) => {
            assert_eq!(e.kind, "rejected");
            assert!(e.message.contains("reserved"), "{}", e.message);
        }
        other => panic!("expected rejected, got {other:?}"),
    }
    // Rolled back, and not on the undo stack.
    exec(&mut c, json!({"op": "get_entity", "entity": "Crate"})).unwrap();
    let status = c.call("status", json!({}), T).unwrap();
    assert_eq!(status["can_undo"], false);
    // Allowed edits still work.
    exec(
        &mut c,
        json!({"op": "rename", "entity": "Crate", "name": "Box"}),
    )
    .unwrap();
    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();
}

/// An editor-style host: its own `History`, shared by local edits and remote commands
/// (`pump_with_history`). One undo stack, events left for the app to drain.
#[test]
fn pump_with_history_shares_one_undo_stack() {
    let mut config = RemoteConfig::new("editor_test");
    config.port = 0;
    let mut endpoint = RemoteEndpoint::start(config).unwrap();
    let addr = endpoint.local_addr();
    let mut app = demo_app(64);
    let world = app.world_mut();
    let mut history = lg_command::History::new();

    // A "local" (inspector) edit first.
    history
        .execute_value(
            world,
            &json!({"op": "set_field", "entity": "Crate", "component": "Transform",
                    "path": "translation.x", "value": 4.0}),
        )
        .unwrap();
    history.drain_events();

    // The remote client sets y, then undoes: the undo must hit the remote edit only.
    let client = std::thread::spawn(move || {
        let mut c = RemoteClient::connect(addr, None, T).unwrap();
        exec(
            &mut c,
            json!({"op": "set_field", "entity": "Crate", "component": "Transform",
                   "path": "translation.y", "value": 9.0}),
        )
        .unwrap();
        let status = c.call("status", json!({}), T).unwrap();
        assert_eq!(status["can_undo"], true);
        exec(&mut c, json!({"op": "undo"})).unwrap();
        exec(&mut c, json!({"op": "undo"})).unwrap();
    });
    let mut events = Vec::new();
    while !client.is_finished() {
        endpoint.pump_with_history(world, &mut history, &mut NoHooks);
        events.extend(history.drain_events());
        std::thread::sleep(Duration::from_millis(2));
    }
    client.join().unwrap();
    endpoint.pump_with_history(world, &mut history, &mut NoHooks);
    events.extend(history.drain_events());

    // Both undos went through the shared stack: the remote edit, then the local one.
    let get = |w: &mut World, path: &str| {
        lg_command::History::new()
            .execute_value(
                w,
                &json!({"op": "get_field", "entity": "Crate", "component": "Transform", "path": path}),
            )
            .unwrap()["value"]
            .as_f64()
            .unwrap()
    };
    assert_ne!(
        get(world, "translation.x"),
        4.0,
        "the local edit was undone remotely"
    );
    assert!(!history.can_undo());
    assert!(history.can_redo());
    // The events of remote commands reached the app: set y, undo y, undo x.
    assert_eq!(events.len(), 3, "{events:?}");
}

/// A host that does not implement `stop` answers `unsupported` (the trait default), and
/// `stop` is a known method (no "unknown method" error).
#[test]
fn stop_is_unsupported_by_default() {
    let mut config = RemoteConfig::new("no_hooks");
    config.port = 0;
    let mut endpoint = RemoteEndpoint::start(config).unwrap();
    let mut world = World::new();
    let mut s = TcpStream::connect(endpoint.local_addr()).unwrap();
    s.write_all(b"{\"id\": 9, \"method\": \"stop\"}\n").unwrap();
    // Wait until the reader thread has queued it, then pump once.
    let mut handled = 0;
    for _ in 0..200 {
        handled = endpoint.pump(&mut world, &mut NoHooks);
        if handled > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(handled, 1);
    s.set_read_timeout(Some(T)).unwrap();
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 9);
    assert_eq!(reply["error"]["kind"], "unsupported", "{reply}");
    assert!(
        reply["error"]["message"].as_str().unwrap().contains("stop"),
        "{reply}"
    );
}
