//! The server side: accepts clients through the handshake and owns one [`Connection`]
//! per player slot.
//!
//! Handshake (see `packet.rs` for the bytes):
//!
//! ```text
//! client                                   server
//!   | ConnectionRequest(client_salt) [1200 B] |
//!   |---------------------------------------->|  remember (addr, client_salt, server_salt)
//!   |        Challenge(client_salt, server_salt) |
//!   |<----------------------------------------|  small reply: no amplification
//!   | ChallengeResponse(salt ^ salt) [1200 B] |
//!   |---------------------------------------->|  proves the client really is at that IP
//!   |        Accepted(session, client_id)     |
//!   |<----------------------------------------|  -> ServerEvent::Connected
//!   |        Payload / Disconnect ...         |
//! ```
//!
//! Why a challenge at all? UDP has no handshake of its own, and the source address of a
//! datagram is trivially forged. Without the challenge, an attacker could fill all 16
//! slots with fake players from made-up addresses. To answer the challenge you must
//! *receive* it, which means you really own the address.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::time::Instant;

use super::connection::Connection;
use super::packet::{self, DenyReason, Packet};
use super::rng::unpredictable_u64;
use super::{
    Channel, ClientId, ConnectionStats, DISCONNECT_REDUNDANCY, DisconnectReason, MAX_PACKET_SIZE,
    MAX_RECV_PER_UPDATE, SendError, SendTicket, ServerConfig, Socket, open_socket,
};

/// Something that happened on the server since the last `receive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerEvent {
    Connected(ClientId),
    Disconnected(ClientId, DisconnectReason),
    Message(ClientId, Channel, Vec<u8>),
}

impl ServerEvent {
    /// The client it is about.
    pub fn client(&self) -> ClientId {
        match self {
            Self::Connected(id) | Self::Disconnected(id, _) | Self::Message(id, ..) => *id,
        }
    }
}

#[derive(Debug)]
struct Slot {
    addr: SocketAddr,
    conn: Connection,
}

#[derive(Debug)]
struct Pending {
    client_salt: u64,
    server_salt: u64,
    created: Instant,
}

pub struct Server {
    socket: Box<dyn Socket>,
    config: ServerConfig,
    slots: Vec<Option<Slot>>,
    by_addr: HashMap<SocketAddr, usize>,
    pending: HashMap<SocketAddr, Pending>,
    events: VecDeque<ServerEvent>,
    /// One byte larger than any valid packet so oversized datagrams are detectable.
    recv_buf: Vec<u8>,
    /// Datagrams that failed to decode (foreign, truncated, malicious).
    invalid_packets: u64,
}

impl Server {
    /// Bind a real UDP socket (wrapped in the simulator if `config.sim` is set).
    pub fn bind(addr: SocketAddr, config: ServerConfig) -> io::Result<Self> {
        Ok(Self::with_socket(open_socket(addr, config.sim)?, config))
    }

    /// Use any [`Socket`] (e.g. a [`MemorySocket`](super::MemorySocket) in tests). The
    /// `config.sim` field is ignored here: wrap the socket yourself if you want it.
    pub fn with_socket(socket: Box<dyn Socket>, config: ServerConfig) -> Self {
        Self {
            socket,
            slots: (0..config.max_clients.min(u16::MAX as usize))
                .map(|_| None)
                .collect(),
            config,
            by_addr: HashMap::new(),
            pending: HashMap::new(),
            events: VecDeque::new(),
            recv_buf: vec![0; MAX_PACKET_SIZE + 1],
            invalid_packets: 0,
        }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Read all waiting packets, run handshakes, and drop timed-out clients. Call once per
    /// tick before `receive`.
    pub fn update(&mut self, now: Instant) {
        for _ in 0..MAX_RECV_PER_UPDATE {
            let (len, from) = match self.socket.recv_from(now, &mut self.recv_buf) {
                Ok(Some(r)) => r,
                Ok(None) => break,
                // E.g. Windows reports ICMP "port unreachable" from an earlier send as an
                // error on a later recv. Not fatal for a UDP server.
                Err(e) => {
                    log::debug!("server recv error: {e}");
                    continue;
                }
            };
            if len > MAX_PACKET_SIZE {
                self.invalid_packets += 1;
                continue;
            }
            // Copy so `handle_packet` can borrow `self` mutably; at most 1200 bytes.
            let data = self.recv_buf[..len].to_vec();
            self.handle_packet(now, from, &data);
        }

        // Timeouts.
        for i in 0..self.slots.len() {
            if self.slots[i]
                .as_ref()
                .is_some_and(|s| s.conn.timed_out(now))
            {
                self.remove_client(now, i, DisconnectReason::TimedOut);
            }
        }
        let hs = self.config.handshake_timeout;
        self.pending
            .retain(|_, p| now.saturating_duration_since(p.created) <= hs);
    }

    /// Next event, oldest first.
    pub fn receive(&mut self) -> Option<ServerEvent> {
        self.events.pop_front()
    }

    /// Queue a message for one client. Goes out on the next [`flush`](Self::flush).
    pub fn send(
        &mut self,
        id: ClientId,
        channel: Channel,
        data: &[u8],
    ) -> Result<SendTicket, SendError> {
        self.slot_mut(id)
            .ok_or(SendError::NotConnected)?
            .conn
            .send(channel, data)
    }

    /// Queue a message for every connected client. Fails only for an oversized message;
    /// a client whose reliable queue is full is skipped (and logged).
    pub fn send_to_all(&mut self, channel: Channel, data: &[u8]) -> Result<(), SendError> {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            let Some(slot) = slot else { continue };
            match slot.conn.send(channel, data) {
                Ok(_) => {}
                Err(e @ SendError::MessageTooLarge { .. }) => return Err(e),
                Err(e) => log::warn!("send_to_all: client {i}: {e}"),
            }
        }
        Ok(())
    }

    /// Send queued messages, resends, acks and keepalives to every client.
    pub fn flush(&mut self, now: Instant) {
        let socket = &mut self.socket;
        for slot in self.slots.iter_mut().flatten() {
            let addr = slot.addr;
            slot.conn.flush(now, &mut |bytes| {
                if let Err(e) = socket.send_to(now, bytes, addr) {
                    log::debug!("server send to {addr}: {e}");
                }
            });
        }
    }

    /// Kick a client. Emits `Disconnected(id, Local)`.
    pub fn disconnect(&mut self, id: ClientId, now: Instant) {
        if self.slot_mut(id).is_some() {
            self.remove_client(now, usize::from(id.0), DisconnectReason::Local);
        }
    }

    /// Disconnect everyone (e.g. before the process exits).
    pub fn shutdown(&mut self, now: Instant) {
        for i in 0..self.slots.len() {
            if self.slots[i].is_some() {
                self.remove_client(now, i, DisconnectReason::Local);
            }
        }
    }

    pub fn is_connected(&self, id: ClientId) -> bool {
        self.slot(id).is_some()
    }

    /// Ids of all connected clients.
    pub fn clients(&self) -> impl Iterator<Item = ClientId> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_some())
            .map(|(i, _)| ClientId(i as u16))
    }

    pub fn num_clients(&self) -> usize {
        self.by_addr.len()
    }

    pub fn client_addr(&self, id: ClientId) -> Option<SocketAddr> {
        self.slot(id).map(|s| s.addr)
    }

    pub fn stats(&self, id: ClientId) -> Option<ConnectionStats> {
        self.slot(id).map(|s| s.conn.stats())
    }

    /// Tickets of messages to `id` whose packets were acknowledged since the last call.
    pub fn drain_acked(&mut self, id: ClientId) -> impl Iterator<Item = SendTicket> + '_ {
        self.slot_mut(id)
            .into_iter()
            .flat_map(|s| s.conn.drain_acked())
    }

    /// Raw sequence numbers of our packets to `id` acknowledged since the last call.
    pub fn drain_acked_packets(&mut self, id: ClientId) -> impl Iterator<Item = u16> + '_ {
        self.slot_mut(id)
            .into_iter()
            .flat_map(|s| s.conn.drain_acked_packets())
    }

    /// Count of datagrams rejected by the decoder (debug/monitoring).
    pub fn invalid_packets(&self) -> u64 {
        self.invalid_packets
    }

    fn slot(&self, id: ClientId) -> Option<&Slot> {
        self.slots.get(usize::from(id.0))?.as_ref()
    }

    fn slot_mut(&mut self, id: ClientId) -> Option<&mut Slot> {
        self.slots.get_mut(usize::from(id.0))?.as_mut()
    }

    fn send_raw(&mut self, now: Instant, packet: &Packet<'_>, to: SocketAddr) {
        let bytes = packet::encode_control(packet);
        if let Err(e) = self.socket.send_to(now, &bytes, to) {
            log::debug!("server send to {to}: {e}");
        }
    }

    fn remove_client(&mut self, now: Instant, index: usize, reason: DisconnectReason) {
        let Some(slot) = self.slots[index].take() else {
            return;
        };
        self.by_addr.remove(&slot.addr);
        let bye = Packet::Disconnect {
            session: slot.conn.session,
        };
        for _ in 0..DISCONNECT_REDUNDANCY {
            self.send_raw(now, &bye, slot.addr);
        }
        log::info!("client {index} ({}) disconnected: {reason:?}", slot.addr);
        self.events
            .push_back(ServerEvent::Disconnected(ClientId(index as u16), reason));
    }

    fn handle_packet(&mut self, now: Instant, from: SocketAddr, data: &[u8]) {
        let Ok(packet) = packet::decode(data) else {
            self.invalid_packets += 1;
            return;
        };
        match packet {
            Packet::ConnectionRequest { client_salt } => self.on_request(now, from, client_salt),
            Packet::ChallengeResponse { session } => self.on_response(now, from, session),
            Packet::Payload { header, messages } => {
                let Some(&index) = self.by_addr.get(&from) else {
                    return;
                };
                let Some(slot) = self.slots[index].as_mut() else {
                    return;
                };
                if header.session != slot.conn.session {
                    return; // spoofed or stale
                }
                let events = &mut self.events;
                let id = ClientId(index as u16);
                slot.conn.on_payload(now, &header, messages, &mut |ch, m| {
                    events.push_back(ServerEvent::Message(id, ch, m));
                });
            }
            Packet::Disconnect { session } => {
                if let Some(&index) = self.by_addr.get(&from)
                    && self.slots[index]
                        .as_ref()
                        .is_some_and(|s| s.conn.session == session)
                {
                    // Don't echo Disconnect packets back; just drop the slot.
                    let slot = self.slots[index].take().expect("checked");
                    self.by_addr.remove(&slot.addr);
                    self.events.push_back(ServerEvent::Disconnected(
                        ClientId(index as u16),
                        DisconnectReason::PeerDisconnected,
                    ));
                }
            }
            // Server-to-client packet types arriving at the server: ignore.
            Packet::Challenge { .. } | Packet::Accepted { .. } | Packet::Denied { .. } => {}
        }
    }

    fn on_request(&mut self, now: Instant, from: SocketAddr, client_salt: u64) {
        if self.by_addr.contains_key(&from) {
            // Already connected from this address; the old connection must time out or
            // disconnect first.
            return;
        }
        if self.by_addr.len() >= self.slots.len() {
            self.send_raw(
                now,
                &Packet::Denied {
                    client_salt,
                    reason: DenyReason::ServerFull,
                },
                from,
            );
            return;
        }
        let server_salt = match self.pending.get(&from) {
            // Request resent (our challenge was lost): answer with the same challenge.
            Some(p) if p.client_salt == client_salt => p.server_salt,
            existing => {
                if existing.is_none() && self.pending.len() >= self.config.max_pending {
                    return; // under a flood; real clients will retry
                }
                let server_salt = unpredictable_u64();
                self.pending.insert(
                    from,
                    Pending {
                        client_salt,
                        server_salt,
                        created: now,
                    },
                );
                server_salt
            }
        };
        self.send_raw(
            now,
            &Packet::Challenge {
                client_salt,
                server_salt,
            },
            from,
        );
    }

    fn on_response(&mut self, now: Instant, from: SocketAddr, session: u64) {
        if let Some(&index) = self.by_addr.get(&from) {
            // Already accepted, but the client did not get our Accepted: send it again.
            if self.slots[index]
                .as_ref()
                .is_some_and(|s| s.conn.session == session)
            {
                self.send_raw(
                    now,
                    &Packet::Accepted {
                        session,
                        client_id: index as u16,
                    },
                    from,
                );
            }
            return;
        }
        let Some(p) = self.pending.get(&from) else {
            return;
        };
        if p.client_salt ^ p.server_salt != session {
            return;
        }
        let client_salt = p.client_salt;
        // The game knows clients by slot number, and it handles events *after* this batch of
        // packets. While the queue still holds events of a slot's previous owner, giving the
        // slot away would make the game act on the new client for something the old one did
        // (say, disconnect it for the old one's refused welcome). So such a slot is not free
        // yet.
        let events = &self.events;
        let settled = |i: usize| !events.iter().any(|e| usize::from(e.client().0) == i);
        let mut free = (0..self.slots.len()).filter(|&i| self.slots[i].is_none());
        let Some(index) = free.clone().find(|&i| settled(i)) else {
            if free.next().is_some() {
                // Next tick it will be. No answer needed: the client repeats its response
                // until it is accepted, like after a lost packet.
                return;
            }
            self.pending.remove(&from);
            self.send_raw(
                now,
                &Packet::Denied {
                    client_salt,
                    reason: DenyReason::ServerFull,
                },
                from,
            );
            return;
        };
        self.pending.remove(&from);
        self.slots[index] = Some(Slot {
            addr: from,
            conn: Connection::new(session, self.config.connection, now),
        });
        self.by_addr.insert(from, index);
        self.send_raw(
            now,
            &Packet::Accepted {
                session,
                client_id: index as u16,
            },
            from,
        );
        log::info!("client {index} connected from {from}");
        self.events
            .push_back(ServerEvent::Connected(ClientId(index as u16)));
    }
}
