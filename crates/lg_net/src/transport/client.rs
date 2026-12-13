//! The client side: runs the handshake (see `server.rs` for the diagram), then owns a
//! single [`Connection`] to the server.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Instant;

use super::connection::Connection;
use super::packet::{self, Packet};
use super::rng::unpredictable_u64;
use super::{
    Channel, ClientConfig, ClientId, ConnectionStats, DISCONNECT_REDUNDANCY, DisconnectReason,
    MAX_PACKET_SIZE, MAX_RECV_PER_UPDATE, SendError, SendTicket, Socket, open_socket,
};

/// Public view of where the client is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    /// Handshake in progress.
    Connecting,
    Connected(ClientId),
    /// Terminal. Create a new `Client` to try again.
    Disconnected(DisconnectReason),
}

/// Something that happened since the last `receive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    Connected(ClientId),
    Disconnected(DisconnectReason),
    Message(Channel, Vec<u8>),
}

#[derive(Debug)]
enum State {
    /// Sending ConnectionRequest until a Challenge arrives.
    Requesting,
    /// Sending ChallengeResponse until Accepted arrives.
    Responding {
        session: u64,
    },
    Connected {
        id: ClientId,
        conn: Box<Connection>,
    },
    Disconnected(DisconnectReason),
}

pub struct Client {
    socket: Box<dyn Socket>,
    server_addr: SocketAddr,
    config: ClientConfig,
    /// Our half of the session secret; also lets us recognise the server's replies.
    client_salt: u64,
    state: State,
    /// Set on the first `update` (we don't read the clock ourselves).
    connect_started: Option<Instant>,
    last_handshake_send: Option<Instant>,
    events: VecDeque<ClientEvent>,
    recv_buf: Vec<u8>,
}

impl Client {
    /// Bind an ephemeral UDP port and start connecting to `server_addr`. Nothing is sent
    /// until the first [`update`](Self::update).
    pub fn connect(server_addr: SocketAddr, config: ClientConfig) -> io::Result<Self> {
        // Port 0 = "any free port". Same IP family as the server.
        let local: SocketAddr = if server_addr.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        Ok(Self::with_socket(
            open_socket(local, config.sim)?,
            server_addr,
            config,
        ))
    }

    /// Use any [`Socket`]. `config.sim` is ignored here (wrap the socket yourself).
    pub fn with_socket(
        socket: Box<dyn Socket>,
        server_addr: SocketAddr,
        config: ClientConfig,
    ) -> Self {
        Self {
            socket,
            server_addr,
            config,
            client_salt: unpredictable_u64(),
            state: State::Requesting,
            connect_started: None,
            last_handshake_send: None,
            events: VecDeque::new(),
            recv_buf: vec![0; MAX_PACKET_SIZE + 1],
        }
    }

    pub fn state(&self) -> ClientState {
        match &self.state {
            State::Requesting | State::Responding { .. } => ClientState::Connecting,
            State::Connected { id, .. } => ClientState::Connected(*id),
            State::Disconnected(r) => ClientState::Disconnected(*r),
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.state, State::Connected { .. })
    }

    pub fn client_id(&self) -> Option<ClientId> {
        match &self.state {
            State::Connected { id, .. } => Some(*id),
            _ => None,
        }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub fn server_addr(&self) -> SocketAddr {
        self.server_addr
    }

    /// Read packets, advance the handshake, check timeouts. Call once per tick.
    pub fn update(&mut self, now: Instant) {
        for _ in 0..MAX_RECV_PER_UPDATE {
            let (len, from) = match self.socket.recv_from(now, &mut self.recv_buf) {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => {
                    log::debug!("client recv error: {e}");
                    continue;
                }
            };
            // Only the server may talk to us; anything else is noise or an attack.
            if from != self.server_addr || len > MAX_PACKET_SIZE {
                continue;
            }
            let data = self.recv_buf[..len].to_vec();
            self.handle_packet(now, &data);
        }

        match &self.state {
            State::Requesting | State::Responding { .. } => {
                let started = *self.connect_started.get_or_insert(now);
                if now.saturating_duration_since(started) > self.config.connect_timeout {
                    self.set_disconnected(DisconnectReason::ConnectTimedOut);
                    return;
                }
                let due = self.last_handshake_send.is_none_or(|t| {
                    now.saturating_duration_since(t) >= self.config.handshake_resend_interval
                });
                if due {
                    self.send_handshake(now);
                }
            }
            State::Connected { conn, .. } => {
                if conn.timed_out(now) {
                    self.send_disconnect(now);
                    self.set_disconnected(DisconnectReason::TimedOut);
                }
            }
            State::Disconnected(_) => {}
        }
    }

    /// Next event, oldest first.
    pub fn receive(&mut self) -> Option<ClientEvent> {
        self.events.pop_front()
    }

    /// Queue a message to the server; it goes out on the next [`flush`](Self::flush).
    pub fn send(&mut self, channel: Channel, data: &[u8]) -> Result<SendTicket, SendError> {
        match &mut self.state {
            State::Connected { conn, .. } => conn.send(channel, data),
            _ => Err(SendError::NotConnected),
        }
    }

    /// Send queued messages, resends, acks and keepalives.
    pub fn flush(&mut self, now: Instant) {
        if let State::Connected { conn, .. } = &mut self.state {
            let socket = &mut self.socket;
            let addr = self.server_addr;
            conn.flush(now, &mut |bytes| {
                if let Err(e) = socket.send_to(now, bytes, addr) {
                    log::debug!("client send: {e}");
                }
            });
        }
    }

    /// Leave the server (sends Disconnect a few times). Emits `Disconnected(Local)`.
    pub fn disconnect(&mut self, now: Instant) {
        if matches!(self.state, State::Disconnected(_)) {
            return;
        }
        self.send_disconnect(now);
        self.set_disconnected(DisconnectReason::Local);
    }

    pub fn stats(&self) -> Option<ConnectionStats> {
        match &self.state {
            State::Connected { conn, .. } => Some(conn.stats()),
            _ => None,
        }
    }

    /// Tickets of our messages whose packets the server acknowledged since the last call.
    pub fn drain_acked(&mut self) -> impl Iterator<Item = SendTicket> + '_ {
        let conn = match &mut self.state {
            State::Connected { conn, .. } => Some(conn),
            _ => None,
        };
        conn.into_iter().flat_map(|c| c.drain_acked())
    }

    /// Raw sequence numbers of our packets acknowledged since the last call.
    pub fn drain_acked_packets(&mut self) -> impl Iterator<Item = u16> + '_ {
        let conn = match &mut self.state {
            State::Connected { conn, .. } => Some(conn),
            _ => None,
        };
        conn.into_iter().flat_map(|c| c.drain_acked_packets())
    }

    fn set_disconnected(&mut self, reason: DisconnectReason) {
        log::info!("client disconnected: {reason:?}");
        self.state = State::Disconnected(reason);
        self.events.push_back(ClientEvent::Disconnected(reason));
    }

    fn send_raw(&mut self, now: Instant, packet: &Packet<'_>) {
        let bytes = packet::encode_control(packet);
        if let Err(e) = self.socket.send_to(now, &bytes, self.server_addr) {
            log::debug!("client send: {e}");
        }
    }

    fn send_handshake(&mut self, now: Instant) {
        let p = match self.state {
            State::Requesting => Packet::ConnectionRequest {
                client_salt: self.client_salt,
            },
            State::Responding { session } => Packet::ChallengeResponse { session },
            _ => return,
        };
        self.send_raw(now, &p);
        self.last_handshake_send = Some(now);
    }

    fn send_disconnect(&mut self, now: Instant) {
        let session = match &self.state {
            State::Connected { conn, .. } => conn.session,
            // During the handshake the server has no slot for us yet; nothing to tear down.
            _ => return,
        };
        for _ in 0..DISCONNECT_REDUNDANCY {
            self.send_raw(now, &Packet::Disconnect { session });
        }
    }

    fn handle_packet(&mut self, now: Instant, data: &[u8]) {
        let Ok(packet) = packet::decode(data) else {
            return;
        };
        match (&mut self.state, packet) {
            (
                State::Requesting,
                Packet::Challenge {
                    client_salt,
                    server_salt,
                },
            ) if client_salt == self.client_salt => {
                self.state = State::Responding {
                    session: client_salt ^ server_salt,
                };
                // Answer right away rather than waiting for the resend timer.
                self.send_handshake(now);
            }
            (
                State::Requesting | State::Responding { .. },
                Packet::Denied {
                    client_salt,
                    reason,
                },
            ) if client_salt == self.client_salt => {
                self.set_disconnected(DisconnectReason::Denied(reason));
            }
            (
                State::Responding { session },
                Packet::Accepted {
                    session: s,
                    client_id,
                },
            ) if s == *session => {
                let id = ClientId(client_id);
                let conn = Connection::new(s, self.config.connection, now);
                self.state = State::Connected {
                    id,
                    conn: Box::new(conn),
                };
                log::info!("connected to {} as client {client_id}", self.server_addr);
                self.events.push_back(ClientEvent::Connected(id));
            }
            (State::Connected { conn, .. }, Packet::Payload { header, messages })
                if header.session == conn.session =>
            {
                let events = &mut self.events;
                conn.on_payload(now, &header, messages, &mut |ch, m| {
                    events.push_back(ClientEvent::Message(ch, m));
                });
            }
            (State::Connected { conn, .. }, Packet::Disconnect { session })
                if session == conn.session =>
            {
                self.set_disconnected(DisconnectReason::PeerDisconnected);
            }
            // Duplicates, stale handshake replies, wrong session, wrong direction: ignore.
            _ => {}
        }
    }
}
