//! Server -> client, inside snapshots: the bytes of one replicated component
//! (`#[derive(Replicate)]`: `lg_reflect::replicate::from_bytes`,
//! `ReplicaRegistration::apply`).
//!
//! Input: `data[0]` picks the type, then two frames (`lg_net_fuzz_support::frames`): the
//! component's bytes in one snapshot, and in the next one. What is checked is described at
//! `lg_net_fuzz_support::components::check_component`.
#![no_main]

use lg_game::rules::{MatchState, PlayerScore};
use lg_net::replication::messages::MAX_NET_COMPONENT_BYTES;
use lg_net_fuzz_support::components::{Kitchen, Spin, Tree, check_component};
use lg_net_fuzz_support::frames;
use libfuzzer_sys::fuzz_target;

/// A snapshot never carries more than this for one component. It matters here because the
/// decoder recurses once per nesting level of [`Tree`], so the size limit is also what
/// bounds the stack.
fn cap(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().min(MAX_NET_COMPONENT_BYTES)]
}

fuzz_target!(|data: &[u8]| {
    let Some((&kind, rest)) = data.split_first() else {
        return;
    };
    let mut parts = frames(rest);
    let first = cap(parts.next().unwrap_or_default());
    let second = cap(parts.next().unwrap_or_default());
    match kind % 5 {
        0 => check_component::<Kitchen>(first, second),
        1 => check_component::<Tree>(first, second),
        2 => check_component::<Spin>(first, second),
        3 => check_component::<MatchState>(first, second),
        _ => check_component::<PlayerScore>(first, second),
    };
});
