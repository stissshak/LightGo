//! Server -> client, reliable channel: kill feed and spawns (`ReliableMessage::decode`).
#![no_main]

use lg_net::replication::ReliableMessage;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = ReliableMessage::decode(data) {
        assert_eq!(ReliableMessage::decode(&m.encode()), Ok(m));
    }
});
