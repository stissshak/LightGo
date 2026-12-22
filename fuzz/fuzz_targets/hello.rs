//! Client -> server, once: the answer to the welcome (`Hello::decode`).
#![no_main]

use lg_net::replication::Hello;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(h) = Hello::decode(data) {
        assert_eq!(Hello::decode(&h.encode()), Ok(h));
    }
});
