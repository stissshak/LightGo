//! Server -> client, every snapshot: `Snapshot::peek_header` + `Snapshot::decode`, full
//! or delta.
//!
//! Input: `data[0]` picks a baseline from `lg_net_fuzz_support::baselines()` (0 = none),
//! the rest is the message. The chosen baseline is re-tagged with the tick the header
//! asks for, so deltas get past the "which baseline?" check and into the body decoder.
//!
//! Round trip: a decoded snapshot re-encoded against the same baseline must decode to
//! itself. If not, the server and client disagree about the world.
#![no_main]

use std::sync::OnceLock;

use lg_net::replication::Snapshot;
use libfuzzer_sys::fuzz_target;

fn baselines() -> &'static [Option<Snapshot>] {
    static B: OnceLock<Vec<Option<Snapshot>>> = OnceLock::new();
    B.get_or_init(lg_net_fuzz_support::baselines)
}

fuzz_target!(|data: &[u8]| {
    let Some((&pick, msg)) = data.split_first() else {
        return;
    };
    let Ok((_tick, base_tick)) = Snapshot::peek_header(msg) else {
        return;
    };
    let base = baselines()[usize::from(pick) % baselines().len()].clone();
    let base = match (base, base_tick) {
        (Some(mut b), Some(t)) => {
            b.tick = t;
            Some(b)
        }
        _ => None,
    };
    let Ok(snap) = Snapshot::decode(msg, base.as_ref()) else {
        return;
    };
    let again = Snapshot::decode(&snap.encode(base.as_ref()), base.as_ref())
        .expect("re-encoded snapshot decodes");
    assert_eq!(again, snap);
});
