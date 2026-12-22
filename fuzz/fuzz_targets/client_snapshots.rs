//! A client receiving a *sequence* of snapshots (frames, see
//! `lg_net_fuzz_support::frames`): history and baselines, prediction start / correction /
//! reset with a server-supplied own state, interpolation of remote players, clock sync.
//!
//! Each frame is `u8 control` + snapshot bytes. `control & 7` = frames to advance after
//! it (each predicting what the clock asks for); bit 3 = jump in the inputs.
#![no_main]

use std::sync::OnceLock;

use lg_core::Tick;
use lg_engine::demo::scripted_input;
use lg_engine::{AabbWorld, MoveConfig};
use lg_net::replication::{ClientConfig, ClientReplication};
use lg_net_fuzz_support::{DT, frames};
use libfuzzer_sys::fuzz_target;

fn world() -> &'static AabbWorld {
    static W: OnceLock<AabbWorld> = OnceLock::new();
    W.get_or_init(lg_net_fuzz_support::world)
}

fuzz_target!(|data: &[u8]| {
    let mut client = ClientReplication::new(ClientConfig::default(), MoveConfig::default());
    for (n, frame) in frames(data).enumerate() {
        if n >= 64 {
            break;
        }
        let Some((&control, snapshot)) = frame.split_first() else {
            continue;
        };
        let _ = client.receive_snapshot(snapshot, world());
        for _ in 0..(control & 7) {
            let ticks = client.advance(DT);
            for _ in 0..ticks {
                let t = client.current_tick().map_or(0, |t| t.0.wrapping_add(1));
                let mut input = scripted_input(Tick(t % 300));
                input.tick = Tick(t);
                input.jump = control & 8 != 0;
                client.predict(input, world());
            }
            let _ = client.input_message();
            let _ = client.remote_players();
            let _ = client.own_render_position();
        }
    }
});
