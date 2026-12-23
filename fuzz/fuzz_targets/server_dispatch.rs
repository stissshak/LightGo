//! Client -> server: any sequence of messages from two hostile clients through the real
//! `GameServer`, while honest clients play on the same server and must not notice. Input
//! format and checks: `lg_net_fuzz_support::server_dispatch`.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    lg_net_fuzz_support::server_dispatch::run(data);
});
