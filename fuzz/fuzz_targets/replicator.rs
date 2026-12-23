//! Server -> client: a *sequence* of snapshots' replicated entities, through
//! `ServerReplicator`, the snapshot codec and `ClientReplicator::apply`. After every
//! snapshot the client's mirror world must equal the snapshot, bit for bit. Input format
//! and checks: `lg_net_fuzz_support::replicator`.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    lg_net_fuzz_support::replicator::run(data);
});
