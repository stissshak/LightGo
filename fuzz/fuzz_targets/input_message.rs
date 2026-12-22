//! Client -> server, every tick: `InputMessage::decode`, then the server's use of it
//! (`ServerReplication::receive_input`, which buffers inputs by tick and acks snapshots,
//! and `tick`, which simulates the decoded inputs).
#![no_main]

use std::sync::OnceLock;

use lg_engine::{AabbWorld, MoveConfig};
use lg_math::Vec3;
use lg_net::replication::{InputMessage, ServerConfig, ServerReplication};
use libfuzzer_sys::fuzz_target;

fn world() -> &'static AabbWorld {
    static W: OnceLock<AabbWorld> = OnceLock::new();
    W.get_or_init(lg_net_fuzz_support::world)
}

fuzz_target!(|data: &[u8]| {
    if let Ok(msg) = InputMessage::decode(data) {
        // Round trip: what decodes re-encodes to something that decodes to the same.
        let again = InputMessage::decode(&msg.encode()).expect("re-encoded message decodes");
        assert_eq!(again, msg);
    }

    // The server side, with the message arriving a few times between ticks (inputs are
    // sent redundantly, so duplicates are normal).
    let mut server = ServerReplication::new(ServerConfig::default(), MoveConfig::default());
    server.connect(1, Vec3::new(0.0, 0.0, 0.0));
    server.connect(2, Vec3::new(2.0, 0.0, 0.0));
    for _ in 0..3 {
        let _ = server.receive_input(1, data);
        server.tick(world());
        let _ = server.build_snapshot(1);
        let _ = server.build_snapshot(2);
    }
    let s = server.state(1).unwrap();
    assert!(s.position.is_finite() && s.velocity.is_finite(), "{s:?}");
});
