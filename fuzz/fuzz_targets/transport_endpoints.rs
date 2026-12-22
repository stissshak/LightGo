//! A connected transport server and client, fed a *sequence* of hostile datagrams
//! (format: `lg_net_fuzz_support::endpoint_ops`).
//!
//! Decoding a single packet (`transport_packet`) is the easy part; the state behind it is
//! where bugs hide: the received-sequence window, ack bits naming packets we never sent,
//! the reliable channel's reorder window, RTT and loss bookkeeping. To get there, a
//! datagram must carry the connection's random session (anything else is dropped at the
//! door, by design), so ops can ask the harness to stamp the real session into the bytes.
#![no_main]

use std::time::Duration;

use lg_net_fuzz_support::endpoint_ops::*;
use lg_net_fuzz_support::{ATTACKER_ADDR, CLIENT_ADDR, Endpoints, SERVER_ADDR, TICK};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut e = Endpoints::connected();
    let mut rest = data;
    let mut ops = 0;
    while let Some((&op, tail)) = rest.split_first() {
        rest = tail;
        ops += 1;
        if ops > 512 {
            break; // bound the work per input; long inputs add nothing new
        }
        let kind = op & 3;
        if kind == STEP {
            let Some((&ms, tail)) = rest.split_first() else {
                break;
            };
            rest = tail;
            e.step(Duration::from_millis(u64::from(ms)), op & WITH_TRAFFIC != 0);
            continue;
        }
        if rest.len() < 2 {
            break;
        }
        let len = usize::from(u16::from_le_bytes([rest[0], rest[1]])).min(rest.len() - 2);
        let bytes = &rest[2..2 + len];
        rest = &rest[2 + len..];
        let (from, to) = match kind {
            TO_SERVER => (CLIENT_ADDR, SERVER_ADDR),
            TO_CLIENT => (SERVER_ADDR, CLIENT_ADDR),
            _ => (ATTACKER_ADDR, SERVER_ADDR),
        };
        e.inject(from, to, bytes, op & WITH_SESSION != 0);
    }
    // Let everything queued be processed, and the timers run.
    for _ in 0..4 {
        e.step(TICK, true);
    }
    // Sanity: stats stay finite and within range whatever the peer sent.
    for id in e.server.clients().collect::<Vec<_>>() {
        let s = e.server.stats(id).unwrap();
        assert!((0.0..=1.0).contains(&s.packet_loss), "{s:?}");
    }
    if let Some(s) = e.client.stats() {
        assert!((0.0..=1.0).contains(&s.packet_loss), "{s:?}");
    }
});
