//! Server -> client: any sequence of messages through the real client, `NetSession`
//! (`handle_events`, `on_welcome`, `apply_snapshot`, `ClientCombat`), connected to a fake
//! server over the in-memory network. Input format and checks:
//! `lg_net_fuzz_support::client_dispatch`.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    lg_net_fuzz_support::client_dispatch::run(data);
});
