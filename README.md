# LightGo

An engine with good network code and RT: a 3D engine for online shooters, written in Rust on Vulkan with hardware ray tracing.

Status: early development (milestone 5: online play on a dedicated server, with client-side
prediction; ray traced glTF test level with sun shadows).

Regenerate the test level with `cargo run -p levelgen`.

## Play

Offline (local simulation, no server):

```sh
cargo run -p client
```

Online: start the dedicated server, then any number of clients (each in its own terminal):

```sh
cargo run -p server                                   # UDP 0.0.0.0:27015, Ctrl+C stops
cargo run -p client -- --connect 127.0.0.1:27015      # player 1
cargo run -p client -- --connect 127.0.0.1:27015      # player 2
```

From another machine use the server's LAN address (UDP port 27015 must be open). The window
title shows connecting / connected / disconnected. Other players are drawn as colored
figures (the color follows the player id).

Controls: click the window to capture the mouse, mouse to look, WASD to move, Space to
jump, Ctrl or C to crouch, left mouse to fire, R to reload, 1 / 2 for the rifle / rocket
launcher (online), F3 to toggle the FPS / network line. Escape releases the mouse; Escape
again quits.

Simulate a bad network on one machine (on the client, the server, or both):

```sh
LIGHTGO_NETSIM="latency=40,jitter=5,loss=2" cargo run -p client -- --connect 127.0.0.1:27015
```

A headless test bot (no window, scripted input; reports prediction corrections and RTT,
exit code 0 = fine):

```sh
cargo run -p server --example bot_client -- --connect 127.0.0.1:27015 --script circle --secs 30
cargo run -p server --example bot_client -- --connect 127.0.0.1:27015 --script shoot --secs 20
```

`--script shoot` fights: it aims at the nearest visible player and fires the rifle (run two
of them against each other, or play against one).

Server options: `--port N` or `LIGHTGO_PORT`, `LIGHTGO_LEVEL` (client and server must load
the same level). Client: `LIGHTGO_CONNECT=host:port` instead of `--connect`, plus the
debugging variables listed at the top of `apps/client/src/main.rs`.

## Requirements

Requirements: Rust 1.87+, a Vulkan 1.3 GPU with ray tracing (RTX 20+, RX 6000+, Arc), the
Vulkan validation layers and `glslc` for shader development.
