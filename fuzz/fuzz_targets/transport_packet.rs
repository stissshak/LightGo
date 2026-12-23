//! Every UDP datagram the game receives goes through `packet::decode` first, and payload
//! packets then through `packet::parse_messages`. Both read raw bytes from anyone on the
//! internet.
//!
//! Besides "never panics", this checks that the encoding is *canonical*: a datagram that
//! decodes must re-encode to the same bytes (except handshake padding, whose content is
//! ignored). A decoder that accepts bytes its own encoder would never write is a sign it
//! misreads something.
#![no_main]

use lg_net::transport::MAX_PACKET_SIZE;
use lg_net::transport::codec::ByteWriter;
use lg_net::transport::packet::{self, Packet};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(p) = packet::decode(data) else {
        return;
    };
    assert!(data.len() <= MAX_PACKET_SIZE);
    match p {
        Packet::Payload { header, messages } => {
            let mut parsed = Vec::new();
            if packet::parse_messages(messages, &mut parsed).is_err() {
                assert!(parsed.is_empty(), "a rejected packet must deliver nothing");
                return;
            }
            // Re-encode header + every message: must give back the input exactly.
            let mut w = ByteWriter::with_limit(MAX_PACKET_SIZE);
            packet::begin_payload(&mut w, &header).unwrap();
            for m in &parsed {
                packet::write_message(&mut w, m.channel, m.id, m.data).unwrap();
            }
            assert_eq!(w.as_slice(), data);
        }
        Packet::ConnectionRequest { .. } | Packet::ChallengeResponse { .. } => {
            // Padded to the full size; only the first 13 bytes carry information.
            let again = packet::encode_control(&p);
            assert_eq!(again.len(), data.len());
            assert_eq!(again[..13], data[..13]);
        }
        _ => assert_eq!(packet::encode_control(&p), data),
    }
});
