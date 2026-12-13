//! Wire format: how every packet looks as bytes.
//!
//! ```text
//! every packet   : protocol_id u32 | packet_type u8 | ...type-specific...
//!
//! 0 ConnectionRequest  (client -> server)  client_salt u64 | zero padding to 1200 bytes
//! 1 Challenge          (server -> client)  client_salt u64 | server_salt u64
//! 2 ChallengeResponse  (client -> server)  session u64     | zero padding to 1200 bytes
//! 3 Accepted           (server -> client)  session u64     | client_id u16
//! 4 Denied             (server -> client)  client_salt u64 | reason u8
//! 5 Payload            (both ways)         session u64 | sequence u16 | ack u16 | ack_bits u32
//!                                          | messages...
//! 6 Disconnect         (both ways)         session u64
//!
//! message (inside Payload, repeated until the packet ends):
//!   channel u8 | [message_id u16, reliable channel only] | len u16 | len bytes
//! ```
//!
//! Why each piece exists:
//! - **protocol_id**: a magic number + version. Packets from other programs, port scanners,
//!   or an older build of the game are dropped in the first 4 bytes.
//! - **padding**: a server must never answer with more bytes than it received, otherwise a
//!   spoofer can send small packets "from" a victim's IP and make our server flood the
//!   victim ("amplification"). Handshake requests are padded to the full packet size, so
//!   our replies are always smaller than the request that triggered them.
//! - **session** (= `client_salt ^ server_salt`): both halves are random and only someone
//!   who actually receives the server's Challenge at that IP knows both. Every later
//!   packet must carry it, so a spoofer who just guesses an IP:port cannot inject packets
//!   or disconnect a player.
//! - **sequence / ack / ack_bits**: see `sequence.rs`.
//!
//! Decoding is strict: wrong size, unknown type, unknown channel or a length that runs
//! past the end => the whole packet is rejected and has no effect.

use super::codec::{ByteReader, ByteWriter, CodecError, CodecResult};
use super::{Channel, MAX_PACKET_SIZE, PROTOCOL_ID};

/// `protocol_id` + `packet_type`.
pub const PREFIX_SIZE: usize = 4 + 1;
/// Prefix + session + sequence + ack + ack_bits.
pub const PAYLOAD_HEADER_SIZE: usize = PREFIX_SIZE + 8 + 2 + 2 + 4;
/// Biggest per-message header: channel + message id + length.
pub const MAX_MESSAGE_HEADER_SIZE: usize = 1 + 2 + 2;
/// Handshake requests are padded to exactly this size (anti-amplification).
pub const PADDED_REQUEST_SIZE: usize = MAX_PACKET_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    ConnectionRequest = 0,
    Challenge = 1,
    ChallengeResponse = 2,
    Accepted = 3,
    Denied = 4,
    Payload = 5,
    Disconnect = 6,
}

impl PacketType {
    fn from_u8(v: u8) -> CodecResult<Self> {
        Ok(match v {
            0 => Self::ConnectionRequest,
            1 => Self::Challenge,
            2 => Self::ChallengeResponse,
            3 => Self::Accepted,
            4 => Self::Denied,
            5 => Self::Payload,
            6 => Self::Disconnect,
            _ => return Err(CodecError::InvalidValue),
        })
    }
}

/// Why the server refused a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    ServerFull,
}

/// Ack header of a payload packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadHeader {
    pub session: u64,
    pub sequence: u16,
    pub ack: u16,
    pub ack_bits: u32,
}

/// One message inside a payload packet, borrowing its bytes from the packet buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireMessage<'a> {
    pub channel: Channel,
    /// Only for [`Channel::Reliable`].
    pub id: u16,
    pub data: &'a [u8],
}

/// A decoded packet. Payload messages are still raw bytes (`messages`), parsed by
/// [`parse_messages`] after the header was accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet<'a> {
    ConnectionRequest {
        client_salt: u64,
    },
    Challenge {
        client_salt: u64,
        server_salt: u64,
    },
    ChallengeResponse {
        session: u64,
    },
    Accepted {
        session: u64,
        client_id: u16,
    },
    Denied {
        client_salt: u64,
        reason: DenyReason,
    },
    Payload {
        header: PayloadHeader,
        messages: &'a [u8],
    },
    Disconnect {
        session: u64,
    },
}

fn write_prefix(w: &mut ByteWriter, ty: PacketType) -> CodecResult<()> {
    w.write_u32(PROTOCOL_ID)?;
    w.write_u8(ty as u8)
}

/// Encode any non-payload packet. (Payload packets are built incrementally by the
/// connection with [`begin_payload`] + [`write_message`].)
pub fn encode_control(packet: &Packet<'_>) -> Vec<u8> {
    let mut w = ByteWriter::with_limit(MAX_PACKET_SIZE);
    // All control packets are tiny or padded to exactly MAX_PACKET_SIZE, so these writes
    // cannot fail; `expect` documents an internal invariant, not input handling.
    let r: CodecResult<()> = (|| {
        match *packet {
            Packet::ConnectionRequest { client_salt } => {
                write_prefix(&mut w, PacketType::ConnectionRequest)?;
                w.write_u64(client_salt)?;
                w.write_zeros(PADDED_REQUEST_SIZE - w.len())?;
            }
            Packet::Challenge {
                client_salt,
                server_salt,
            } => {
                write_prefix(&mut w, PacketType::Challenge)?;
                w.write_u64(client_salt)?;
                w.write_u64(server_salt)?;
            }
            Packet::ChallengeResponse { session } => {
                write_prefix(&mut w, PacketType::ChallengeResponse)?;
                w.write_u64(session)?;
                w.write_zeros(PADDED_REQUEST_SIZE - w.len())?;
            }
            Packet::Accepted { session, client_id } => {
                write_prefix(&mut w, PacketType::Accepted)?;
                w.write_u64(session)?;
                w.write_u16(client_id)?;
            }
            Packet::Denied {
                client_salt,
                reason,
            } => {
                write_prefix(&mut w, PacketType::Denied)?;
                w.write_u64(client_salt)?;
                w.write_u8(match reason {
                    DenyReason::ServerFull => 0,
                })?;
            }
            Packet::Disconnect { session } => {
                write_prefix(&mut w, PacketType::Disconnect)?;
                w.write_u64(session)?;
            }
            Packet::Payload { header, messages } => {
                begin_payload(&mut w, &header)?;
                w.write_bytes(messages)?;
            }
        }
        Ok(())
    })();
    r.expect("control packets always fit in MAX_PACKET_SIZE");
    w.into_vec()
}

/// Start a payload packet: prefix + ack header. Messages are appended after.
pub fn begin_payload(w: &mut ByteWriter, h: &PayloadHeader) -> CodecResult<()> {
    write_prefix(w, PacketType::Payload)?;
    w.write_u64(h.session)?;
    w.write_u16(h.sequence)?;
    w.write_u16(h.ack)?;
    w.write_u32(h.ack_bits)
}

/// Encoded size of a message with `len` data bytes on `channel`.
pub fn message_wire_size(channel: Channel, len: usize) -> usize {
    match channel {
        Channel::Unreliable => 1 + 2 + len,
        Channel::Reliable => 1 + 2 + 2 + len,
    }
}

/// Append one message. All-or-nothing (checks space first).
pub fn write_message(
    w: &mut ByteWriter,
    channel: Channel,
    id: u16,
    data: &[u8],
) -> CodecResult<()> {
    if message_wire_size(channel, data.len()) > w.remaining() || data.len() > u16::MAX as usize {
        return Err(CodecError::Overflow);
    }
    w.write_u8(channel as u8)?;
    if channel == Channel::Reliable {
        w.write_u16(id)?;
    }
    w.write_u16(data.len() as u16)?;
    w.write_bytes(data)
}

/// Decode a packet's prefix and fixed fields. Returns `Err` for anything that is not a
/// well-formed packet of our protocol.
pub fn decode(bytes: &[u8]) -> CodecResult<Packet<'_>> {
    if bytes.len() > MAX_PACKET_SIZE {
        return Err(CodecError::InvalidValue);
    }
    let mut r = ByteReader::new(bytes);
    if r.read_u32()? != PROTOCOL_ID {
        return Err(CodecError::InvalidValue);
    }
    let ty = PacketType::from_u8(r.read_u8()?)?;
    let packet = match ty {
        PacketType::ConnectionRequest | PacketType::ChallengeResponse => {
            // Padding is mandatory: an unpadded request could be used for amplification.
            if bytes.len() != PADDED_REQUEST_SIZE {
                return Err(CodecError::InvalidValue);
            }
            let v = r.read_u64()?;
            r.read_rest();
            if ty == PacketType::ConnectionRequest {
                Packet::ConnectionRequest { client_salt: v }
            } else {
                Packet::ChallengeResponse { session: v }
            }
        }
        PacketType::Challenge => Packet::Challenge {
            client_salt: r.read_u64()?,
            server_salt: r.read_u64()?,
        },
        PacketType::Accepted => Packet::Accepted {
            session: r.read_u64()?,
            client_id: r.read_u16()?,
        },
        PacketType::Denied => Packet::Denied {
            client_salt: r.read_u64()?,
            reason: match r.read_u8()? {
                0 => DenyReason::ServerFull,
                _ => return Err(CodecError::InvalidValue),
            },
        },
        PacketType::Disconnect => Packet::Disconnect {
            session: r.read_u64()?,
        },
        PacketType::Payload => {
            let header = PayloadHeader {
                session: r.read_u64()?,
                sequence: r.read_u16()?,
                ack: r.read_u16()?,
                ack_bits: r.read_u32()?,
            };
            Packet::Payload {
                header,
                messages: r.read_rest(),
            }
        }
    };
    // Trailing garbage after a fixed-size packet = not a packet we wrote.
    if !r.is_empty() {
        return Err(CodecError::InvalidValue);
    }
    Ok(packet)
}

/// Parse all messages of a payload packet into `out` (cleared first). On error `out` is
/// left empty, so a malformed packet delivers nothing.
pub fn parse_messages<'a>(bytes: &'a [u8], out: &mut Vec<WireMessage<'a>>) -> CodecResult<()> {
    out.clear();
    let mut r = ByteReader::new(bytes);
    let result = (|| {
        while !r.is_empty() {
            let channel = Channel::from_u8(r.read_u8()?).ok_or(CodecError::InvalidValue)?;
            let id = if channel == Channel::Reliable {
                r.read_u16()?
            } else {
                0
            };
            let len = r.read_u16()? as usize;
            let data = r.read_bytes(len)?;
            out.push(WireMessage { channel, id, data });
        }
        Ok(())
    })();
    if result.is_err() {
        out.clear();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_roundtrip_and_sizes() {
        let packets = [
            Packet::ConnectionRequest { client_salt: 1 },
            Packet::Challenge {
                client_salt: 1,
                server_salt: 2,
            },
            Packet::ChallengeResponse { session: 3 },
            Packet::Accepted {
                session: 3,
                client_id: 7,
            },
            Packet::Denied {
                client_salt: 1,
                reason: DenyReason::ServerFull,
            },
            Packet::Disconnect { session: 3 },
        ];
        for p in &packets {
            let bytes = encode_control(p);
            assert_eq!(&decode(&bytes).unwrap(), p);
            // Anti-amplification: every server reply is smaller than a request.
            if matches!(
                p,
                Packet::Challenge { .. } | Packet::Accepted { .. } | Packet::Denied { .. }
            ) {
                assert!(bytes.len() < PADDED_REQUEST_SIZE);
            }
        }
    }

    #[test]
    fn rejects_foreign_and_truncated() {
        let mut bytes = encode_control(&Packet::Disconnect { session: 9 });
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        bytes.push(0);
        assert!(decode(&bytes).is_err(), "trailing bytes");
        let mut foreign = encode_control(&Packet::Disconnect { session: 9 });
        foreign[0] ^= 1;
        assert!(decode(&foreign).is_err(), "wrong protocol id");
        // Unpadded request.
        let req = encode_control(&Packet::ConnectionRequest { client_salt: 1 });
        assert!(decode(&req[..100]).is_err());
    }

    #[test]
    fn payload_messages() {
        let h = PayloadHeader {
            session: 5,
            sequence: 1,
            ack: 2,
            ack_bits: 3,
        };
        let mut w = ByteWriter::with_limit(MAX_PACKET_SIZE);
        begin_payload(&mut w, &h).unwrap();
        assert_eq!(w.len(), PAYLOAD_HEADER_SIZE);
        write_message(&mut w, Channel::Reliable, 42, b"hello").unwrap();
        write_message(&mut w, Channel::Unreliable, 0, b"").unwrap();
        let bytes = w.into_vec();
        let Packet::Payload { header, messages } = decode(&bytes).unwrap() else {
            panic!()
        };
        assert_eq!(header, h);
        let mut out = Vec::new();
        parse_messages(messages, &mut out).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, 42);
        assert_eq!(out[0].data, b"hello");
        assert_eq!(out[1].channel, Channel::Unreliable);
        // A length that lies -> whole packet rejected.
        let mut bad = messages.to_vec();
        bad[3] = 0xFF;
        assert!(parse_messages(&bad, &mut out).is_err());
        assert!(out.is_empty());
    }
}
