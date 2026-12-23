//! End-to-end transport tests. Most run on the in-memory network with a fake clock, so
//! they are fast and deterministic (the simulator RNG is seeded).

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lg_net::transport::*;

const TICK: Duration = Duration::from_micros(15_625); // 64 Hz

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], port))
}

const SERVER: u16 = 27015;

/// A server and N clients on one `MemoryNetwork`, stepped together.
struct World {
    net: MemoryNetwork,
    now: Instant,
    server: Server,
    clients: Vec<Client>,
    server_events: Vec<ServerEvent>,
    client_events: Vec<Vec<ClientEvent>>,
    /// Simulated time per `step` (default: one 64 Hz tick).
    dt: Duration,
}

impl World {
    fn new(server_cfg: ServerConfig, server_sim: Option<SimConfig>) -> Self {
        let net = MemoryNetwork::new();
        let sock = net.socket(addr(SERVER));
        let sock: Box<dyn Socket> = match server_sim {
            Some(s) => Box::new(SimulatedSocket::new(sock, s)),
            None => Box::new(sock),
        };
        Self {
            server: Server::with_socket(sock, server_cfg),
            net,
            now: Instant::now(),
            clients: Vec::new(),
            server_events: Vec::new(),
            client_events: Vec::new(),
            dt: TICK,
        }
    }

    fn add_client(&mut self, cfg: ClientConfig, sim: Option<SimConfig>) -> usize {
        let i = self.clients.len();
        let sock = self.net.socket(addr(40_000 + i as u16));
        let sock: Box<dyn Socket> = match sim {
            Some(s) => Box::new(SimulatedSocket::new(sock, s)),
            None => Box::new(sock),
        };
        self.clients
            .push(Client::with_socket(sock, addr(SERVER), cfg));
        self.client_events.push(Vec::new());
        i
    }

    /// One tick: update everyone, collect events, flush everyone.
    fn step(&mut self) {
        self.now += self.dt;
        self.server.update(self.now);
        while let Some(e) = self.server.receive() {
            self.server_events.push(e);
        }
        for (c, ev) in self.clients.iter_mut().zip(&mut self.client_events) {
            c.update(self.now);
            while let Some(e) = c.receive() {
                ev.push(e);
            }
        }
        self.server.flush(self.now);
        for c in &mut self.clients {
            c.flush(self.now);
        }
    }

    fn step_for(&mut self, d: Duration) {
        let end = self.now + d;
        while self.now < end {
            self.step();
        }
    }

    fn step_until(&mut self, max: Duration, mut done: impl FnMut(&World) -> bool) -> bool {
        let end = self.now + max;
        while self.now < end {
            self.step();
            if done(self) {
                return true;
            }
        }
        false
    }

    fn connect_all(&mut self) {
        assert!(
            self.step_until(Duration::from_secs(3), |w| w
                .clients
                .iter()
                .all(Client::is_connected)),
            "clients failed to connect"
        );
    }

    fn server_messages(&self, ch: Channel) -> Vec<(ClientId, Vec<u8>)> {
        self.server_events
            .iter()
            .filter_map(|e| match e {
                ServerEvent::Message(id, c, m) if *c == ch => Some((*id, m.clone())),
                _ => None,
            })
            .collect()
    }

    fn client_messages(&self, i: usize, ch: Channel) -> Vec<Vec<u8>> {
        self.client_events[i]
            .iter()
            .filter_map(|e| match e {
                ClientEvent::Message(c, m) if *c == ch => Some(m.clone()),
                _ => None,
            })
            .collect()
    }
}

fn bad_network(seed: u64) -> SimConfig {
    SimConfig {
        outgoing: LinkConditions {
            latency: Duration::from_millis(30),
            jitter: Duration::from_millis(20),
            loss: 0.20,
            duplicate: 0.05,
            reorder: 0.10,
            reorder_delay: Duration::from_millis(50),
        },
        incoming: LinkConditions::default(),
        seed,
    }
}

#[test]
fn handshake_success() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), None);
    assert_eq!(w.clients[0].state(), ClientState::Connecting);
    w.connect_all();
    assert_eq!(w.clients[0].state(), ClientState::Connected(ClientId(0)));
    assert_eq!(w.server_events, vec![ServerEvent::Connected(ClientId(0))]);
    assert_eq!(
        w.client_events[0],
        vec![ClientEvent::Connected(ClientId(0))]
    );
    assert_eq!(w.server.num_clients(), 1);
    assert_eq!(w.server.client_addr(ClientId(0)), Some(addr(40_000)));
}

#[test]
fn handshake_survives_loss() {
    // Handshake packets are lost too; the resend timer must recover.
    let mut w = World::new(ServerConfig::default(), Some(bad_network(1)));
    w.add_client(ClientConfig::default(), Some(bad_network(2)));
    w.connect_all();
}

#[test]
fn handshake_denied_when_full() {
    let cfg = ServerConfig {
        max_clients: 1,
        ..Default::default()
    };
    let mut w = World::new(cfg, None);
    w.add_client(ClientConfig::default(), None);
    w.connect_all();
    w.add_client(ClientConfig::default(), None);
    w.step_for(Duration::from_millis(500));
    assert_eq!(
        w.clients[1].state(),
        ClientState::Disconnected(DisconnectReason::Denied(DenyReason::ServerFull))
    );
    assert!(w.clients[0].is_connected());
    assert_eq!(w.server.num_clients(), 1);
}

#[test]
fn handshake_times_out_without_server() {
    let net = MemoryNetwork::new();
    let mut c = Client::with_socket(
        Box::new(net.socket(addr(1))),
        addr(SERVER), // nobody there
        ClientConfig::default(),
    );
    let mut now = Instant::now();
    for _ in 0..(6 * 64) {
        now += TICK;
        c.update(now);
    }
    assert_eq!(
        c.state(),
        ClientState::Disconnected(DisconnectReason::ConnectTimedOut)
    );
    assert_eq!(
        c.receive(),
        Some(ClientEvent::Disconnected(DisconnectReason::ConnectTimedOut))
    );
}

#[test]
fn connection_times_out_both_sides() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), None);
    w.connect_all();
    // Idle but alive: keepalives keep it up well past the timeout.
    w.step_for(Duration::from_secs(8));
    assert!(w.clients[0].is_connected());
    assert_eq!(w.server.num_clients(), 1);

    // Client vanishes (stops updating): server times it out after ~5 s.
    let mut c = w.clients.pop().unwrap();
    let start = w.now;
    assert!(w.step_until(Duration::from_secs(6), |w| w.server.num_clients() == 0));
    let took = w.now - start;
    assert!(took >= Duration::from_secs(5), "{took:?}");
    assert_eq!(
        w.server_events.last(),
        Some(&ServerEvent::Disconnected(
            ClientId(0),
            DisconnectReason::TimedOut
        ))
    );
    // The server sent Disconnect packets; the client, updated now, sees them.
    c.update(w.now);
    assert_eq!(
        c.state(),
        ClientState::Disconnected(DisconnectReason::PeerDisconnected)
    );
}

#[test]
fn client_side_timeout() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), None);
    w.connect_all();
    // Server vanishes.
    let mut c = w.clients.pop().unwrap();
    drop(w.server);
    let mut now = w.now;
    for _ in 0..(6 * 64) {
        now += TICK;
        c.update(now);
        c.flush(now);
    }
    assert_eq!(
        c.state(),
        ClientState::Disconnected(DisconnectReason::TimedOut)
    );
}

#[test]
fn explicit_disconnect_and_slot_reuse() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), None);
    w.add_client(ClientConfig::default(), None);
    w.connect_all();
    let now = w.now;
    let id0 = w.clients[0].client_id().unwrap();
    w.clients[0].disconnect(now);
    w.step();
    assert!(w.server_events.contains(&ServerEvent::Disconnected(
        id0,
        DisconnectReason::PeerDisconnected
    )));
    assert!(!w.server.is_connected(id0));
    // A new client gets the free slot.
    w.add_client(ClientConfig::default(), None);
    assert!(w.step_until(Duration::from_secs(1), |w| w.clients[2].is_connected()));
    assert_eq!(w.clients[2].client_id(), Some(id0));

    // Server kicks a client.
    let id1 = w.clients[1].client_id().unwrap();
    let now = w.now;
    w.server.disconnect(id1, now);
    w.step();
    assert_eq!(
        w.clients[1].state(),
        ClientState::Disconnected(DisconnectReason::PeerDisconnected)
    );
}

/// Found by fuzzing (`server_dispatch`): events are handled after a whole batch of packets,
/// so a slot freed and taken again within one batch had two owners in the event queue, and
/// the game answered the old owner's messages by acting on the new one.
#[test]
fn a_slot_is_not_reused_while_its_events_are_unread() {
    let mut w = World::new(
        ServerConfig {
            max_clients: 1,
            ..ServerConfig::default()
        },
        None,
    );
    w.add_client(ClientConfig::default(), None);
    w.connect_all();
    // The second client is one packet away from being accepted...
    w.add_client(ClientConfig::default(), None);
    let now = w.now;
    w.clients[0].send(Channel::Reliable, b"bye").unwrap();
    w.clients[0].flush(now);
    w.clients[0].disconnect(now);
    w.clients[1].update(now); // request
    w.server.update(now); // reads "bye", the disconnect and the request: challenge
    w.clients[1].update(now); // response
    // ...when the server reads its response with the first one's events still unread.
    w.server.update(now);
    assert_eq!(w.server.num_clients(), 0, "the slot still has a history");
    let events: Vec<_> = std::iter::from_fn(|| w.server.receive()).collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events.iter().all(|e| e.client() == ClientId(0)));
    // The client just repeats its response and gets in: a delay, not a refusal.
    assert!(w.step_until(Duration::from_secs(1), |w| w.clients[1].is_connected()));
    assert_eq!(w.clients[1].client_id(), Some(ClientId(0)));
}

#[test]
fn messages_both_ways_and_send_to_all() {
    let mut w = World::new(ServerConfig::default(), None);
    for _ in 0..3 {
        w.add_client(ClientConfig::default(), None);
    }
    w.connect_all();
    w.server
        .send_to_all(Channel::Reliable, b"round start")
        .unwrap();
    w.server
        .send_to_all(Channel::Unreliable, b"snapshot")
        .unwrap();
    w.clients[1].send(Channel::Reliable, b"hi from 1").unwrap();
    w.step();
    w.step();
    for i in 0..3 {
        assert_eq!(
            w.client_messages(i, Channel::Reliable),
            vec![b"round start".to_vec()]
        );
        assert_eq!(
            w.client_messages(i, Channel::Unreliable),
            vec![b"snapshot".to_vec()]
        );
    }
    assert_eq!(
        w.server_messages(Channel::Reliable),
        vec![(w.clients[1].client_id().unwrap(), b"hi from 1".to_vec())]
    );
    assert_eq!(
        w.server.send(ClientId(9), Channel::Reliable, b"x"),
        Err(SendError::NotConnected)
    );
}

/// Sends `total` numbered reliable messages each way over a lossy, reordering,
/// duplicating network and checks each side got all of them exactly once, in order.
#[test]
fn reliable_in_order_under_loss_and_reorder() {
    let mut w = World::new(ServerConfig::default(), Some(bad_network(11)));
    w.add_client(ClientConfig::default(), Some(bad_network(12)));
    w.connect_all();
    let id = w.clients[0].client_id().unwrap();

    let total = 2000u32;
    let (mut sent_c, mut sent_s) = (0u32, 0u32);
    let mut ticks = 0;
    while (w.server_messages(Channel::Reliable).len() as u32) < total
        || (w.client_messages(0, Channel::Reliable).len() as u32) < total
    {
        // Send a few per tick, backing off when the queue is full (as a game should).
        for _ in 0..8 {
            if sent_c < total {
                // Vary sizes so packing/splitting is exercised.
                let mut m = sent_c.to_le_bytes().to_vec();
                m.resize(4 + (sent_c as usize * 37) % 300, 0xAB);
                if w.clients[0].send(Channel::Reliable, &m).is_ok() {
                    sent_c += 1;
                }
            }
            if sent_s < total
                && w.server
                    .send(id, Channel::Reliable, &sent_s.to_le_bytes())
                    .is_ok()
            {
                sent_s += 1;
            }
        }
        w.step();
        ticks += 1;
        assert!(
            ticks < 64 * 120,
            "stalled: c->s {} s->c {}",
            w.server_messages(Channel::Reliable).len(),
            w.client_messages(0, Channel::Reliable).len()
        );
    }
    let to_server: Vec<u32> = w
        .server_messages(Channel::Reliable)
        .iter()
        .map(|(_, m)| u32::from_le_bytes(m[..4].try_into().unwrap()))
        .collect();
    let to_client: Vec<u32> = w
        .client_messages(0, Channel::Reliable)
        .iter()
        .map(|m| u32::from_le_bytes(m[..4].try_into().unwrap()))
        .collect();
    let expected: Vec<u32> = (0..total).collect();
    assert_eq!(to_server, expected);
    assert_eq!(to_client, expected);
    let stats = w.clients[0].stats().unwrap();
    assert!(stats.reliable_resends > 0, "loss must have forced resends");
    // Loss estimate is in the right ballpark of the simulated 20%.
    assert!(
        (0.08..0.35).contains(&stats.packet_loss),
        "loss estimate {}",
        stats.packet_loss
    );
    assert!(w.clients[0].is_connected());
}

/// Unreliable messages keep flowing with their normal latency even while reliable
/// messages are stuck waiting for resends (no head-of-line blocking).
#[test]
fn unreliable_does_not_stall() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), Some(bad_network(21)));
    w.connect_all();
    let ticks = 64 * 10;
    for t in 0..ticks as u32 {
        w.clients[0]
            .send(Channel::Unreliable, &t.to_le_bytes())
            .unwrap();
        let _ = w.clients[0].send(Channel::Reliable, &t.to_le_bytes());
        w.step();
    }
    w.step_for(Duration::from_millis(200));
    // Every unreliable message arrives within latency + jitter + reorder delay + a tick,
    // regardless of losses before it.
    let msgs = w.server_messages(Channel::Unreliable);
    let delivered = msgs.len() as f64 / ticks as f64;
    assert!((0.70..0.90).contains(&delivered), "delivered {delivered}");
    let mut seen = std::collections::HashSet::new();
    for (_, m) in &msgs {
        let t = u32::from_le_bytes(m[..].try_into().unwrap());
        assert!(
            seen.insert(t),
            "unreliable message {t} delivered twice (dup filter)"
        );
    }
}

/// Stronger no-stall check: measure the latency of each unreliable message directly.
#[test]
fn unreliable_latency_is_bounded_under_loss() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), Some(bad_network(31)));
    w.connect_all();
    let mut worst = Duration::ZERO;
    let mut sent_at = std::collections::HashMap::new();
    for t in 0..(64 * 5) as u32 {
        w.clients[0]
            .send(Channel::Unreliable, &t.to_le_bytes())
            .unwrap();
        let _ = w.clients[0].send(Channel::Reliable, &[0; 200]);
        sent_at.insert(t, w.now);
        let before = w.server_events.len();
        w.step();
        for e in &w.server_events[before..] {
            if let ServerEvent::Message(_, Channel::Unreliable, m) = e {
                let t = u32::from_le_bytes(m[..].try_into().unwrap());
                worst = worst.max(w.now - sent_at[&t]);
            }
        }
    }
    // 30 ms latency + 20 ms jitter + 50 ms reorder, plus 3 ticks of rounding: the
    // simulator releases on the next call after the deadline, the server reads on its
    // next update, and we stamp `sent_at` one tick before the flush.
    assert!(
        worst <= Duration::from_millis(100) + 3 * TICK,
        "worst {worst:?}"
    );
}

#[test]
fn rtt_converges_to_simulated_latency() {
    // 50 ms each way = 100 ms round trip.
    let one_way = |seed| SimConfig {
        outgoing: LinkConditions {
            latency: Duration::from_millis(50),
            ..Default::default()
        },
        incoming: LinkConditions::default(),
        seed,
    };
    let mut w = World::new(ServerConfig::default(), Some(one_way(1)));
    w.add_client(ClientConfig::default(), Some(one_way(2)));
    w.connect_all();
    // Step at 1 ms so the result measures the estimator, not 64 Hz tick rounding (at
    // 64 Hz, 50 ms becomes 4 ticks = 62.5 ms each way). Game-rate sends every 16 steps.
    w.dt = Duration::from_millis(1);
    let id = w.clients[0].client_id().unwrap();
    for i in 0..3000 {
        if i % 16 == 0 {
            w.server.send(id, Channel::Unreliable, b"snap").unwrap();
            w.clients[0].send(Channel::Unreliable, b"input").unwrap();
        }
        w.step();
    }
    let c = w.clients[0].stats().unwrap().rtt;
    let s = w.server.stats(id).unwrap().rtt;
    for rtt in [c, s] {
        // Up to one game tick above 100 ms: packets that carry no messages (acks,
        // keepalives) are only acked by the peer's next game-rate packet, and that wait
        // is part of the measured round trip.
        assert!(
            rtt >= Duration::from_millis(100) && rtt <= Duration::from_millis(102) + TICK,
            "rtt {rtt:?}"
        );
    }
    assert!(w.clients[0].stats().unwrap().packet_loss < 0.01);
}

#[test]
fn acked_tickets_report_delivered_messages() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), None);
    w.connect_all();
    let id = w.clients[0].client_id().unwrap();
    let mut tickets = Vec::new();
    for i in 0..10u8 {
        tickets.push(w.server.send(id, Channel::Unreliable, &[i]).unwrap());
        w.step();
    }
    // Client sends traffic back so acks flow.
    w.step_for(Duration::from_millis(200));
    let acked: Vec<SendTicket> = w.server.drain_acked(id).collect();
    assert_eq!(acked, tickets);
    assert_eq!(w.server.drain_acked(id).count(), 0, "drained");
    assert!(w.server.drain_acked_packets(id).count() > 0);
    // Tickets are increasing per connection.
    assert!(tickets.windows(2).all(|p| p[0] < p[1]));
}

#[test]
fn oversized_message_rejected_cleanly() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), None);
    w.connect_all();
    let too_big = vec![1u8; MAX_MESSAGE_SIZE + 1];
    assert_eq!(
        w.clients[0].send(Channel::Unreliable, &too_big),
        Err(SendError::MessageTooLarge {
            size: MAX_MESSAGE_SIZE + 1,
            max: MAX_MESSAGE_SIZE
        })
    );
    assert!(matches!(
        w.server.send_to_all(Channel::Reliable, &too_big),
        Err(SendError::MessageTooLarge { .. })
    ));
    // The biggest legal message still goes through, on both channels.
    let max = vec![2u8; MAX_MESSAGE_SIZE];
    w.clients[0].send(Channel::Unreliable, &max).unwrap();
    w.clients[0].send(Channel::Reliable, &max).unwrap();
    w.step_for(Duration::from_millis(100));
    assert_eq!(w.server_messages(Channel::Unreliable).len(), 1);
    assert_eq!(w.server_messages(Channel::Reliable)[0].1, max);
    assert!(w.clients[0].is_connected());
}

/// A socket wrapper that records everything sent through it (to get real packets to
/// mutate in the fuzz test).
struct Tap<S: Socket> {
    inner: S,
    log: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl<S: Socket> Socket for Tap<S> {
    fn send_to(&mut self, now: Instant, data: &[u8], to: SocketAddr) -> io::Result<()> {
        self.log.lock().unwrap().push(data.to_vec());
        self.inner.send_to(now, data, to)
    }
    fn recv_from(
        &mut self,
        now: Instant,
        buf: &mut [u8],
    ) -> io::Result<Option<(usize, SocketAddr)>> {
        self.inner.recv_from(now, buf)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[test]
fn garbage_and_foreign_packets_are_ignored() {
    let net = MemoryNetwork::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut server = Server::with_socket(
        Box::new(Tap {
            inner: net.socket(addr(SERVER)),
            log: log.clone(),
        }),
        ServerConfig::default(),
    );
    let client_addr = addr(40_000);
    let mut client = Client::with_socket(
        Box::new(Tap {
            inner: net.socket(client_addr),
            log: log.clone(),
        }),
        addr(SERVER),
        ClientConfig::default(),
    );
    let mut now = Instant::now();
    let tick = |server: &mut Server, client: &mut Client, now: &mut Instant| {
        *now += TICK;
        server.update(*now);
        client.update(*now);
        let _ = server.send_to_all(Channel::Unreliable, b"snap");
        let _ = server.send_to_all(Channel::Reliable, b"event");
        let _ = client.send(Channel::Reliable, b"chat");
        server.flush(*now);
        client.flush(*now);
    };
    for _ in 0..30 {
        tick(&mut server, &mut client, &mut now);
    }
    assert!(client.is_connected());
    while server.receive().is_some() {}
    while client.receive().is_some() {}

    let samples: Vec<Vec<u8>> = log.lock().unwrap().clone();
    let mut rng = SimRng::new(0xF0F0);
    let attacker = addr(666);
    for round in 0..20_000u32 {
        let mutated = rng.chance(0.5);
        let mut pkt = if !mutated {
            // Completely random bytes, any length (including > MAX_PACKET_SIZE).
            let len = (rng.next_u64() % 1500) as usize;
            (0..len).map(|_| rng.next_u64() as u8).collect::<Vec<u8>>()
        } else {
            // A real packet with a few bytes flipped/truncated/extended.
            let mut p = samples[(rng.next_u64() as usize) % samples.len()].clone();
            for _ in 0..1 + rng.next_u64() % 4 {
                if p.is_empty() {
                    break;
                }
                let i = (rng.next_u64() as usize) % p.len();
                p[i] ^= 1 << (rng.next_u64() % 8);
            }
            match rng.next_u64() % 4 {
                0 => p.truncate((rng.next_u64() as usize) % (p.len() + 1)),
                1 => p.extend((0..rng.next_u64() % 64).map(|_| rng.next_u64() as u8)),
                _ => {}
            }
            p
        };
        // Keep the protocol id intact half the time so we get past the first check.
        if rng.chance(0.5) && pkt.len() >= 4 {
            pkt[..4].copy_from_slice(&PROTOCOL_ID.to_le_bytes());
        }
        // Random garbage may claim to come from anyone, including the real peers.
        // Mutated *real* packets only come from the attacker's own address: replaying
        // sniffed packets from a peer's address requires being on the network path,
        // which no UDP game protocol without encryption can stop (see docs).
        let from = if mutated {
            attacker
        } else {
            match round % 3 {
                0 => attacker,
                1 => client_addr,
                _ => addr(SERVER),
            }
        };
        let to = if rng.chance(0.5) {
            addr(SERVER)
        } else {
            client_addr
        };
        net.inject(from, to, &pkt);
        if round % 50 == 0 {
            tick(&mut server, &mut client, &mut now);
        }
    }
    for _ in 0..10 {
        tick(&mut server, &mut client, &mut now);
    }
    // Still connected, and nothing forged was delivered: only the real messages.
    assert!(client.is_connected(), "{:?}", client.state());
    assert_eq!(server.num_clients(), 1);
    while let Some(e) = server.receive() {
        match e {
            ServerEvent::Message(_, Channel::Reliable, m) => assert_eq!(m, b"chat"),
            other => panic!("unexpected server event {other:?}"),
        }
    }
    while let Some(e) = client.receive() {
        match e {
            ClientEvent::Message(Channel::Unreliable, m) => assert_eq!(m, b"snap"),
            ClientEvent::Message(Channel::Reliable, m) => assert_eq!(m, b"event"),
            other => panic!("unexpected client event {other:?}"),
        }
    }
    assert!(server.invalid_packets() > 0);
}

#[test]
fn spoofed_disconnect_with_wrong_session_is_ignored() {
    let mut w = World::new(ServerConfig::default(), None);
    w.add_client(ClientConfig::default(), None);
    w.connect_all();
    // Forge a Disconnect "from" the client with a guessed session.
    let mut p = PROTOCOL_ID.to_le_bytes().to_vec();
    p.push(6); // Disconnect
    p.extend_from_slice(&12345u64.to_le_bytes());
    w.net.inject(addr(40_000), addr(SERVER), &p);
    w.step();
    assert_eq!(w.server.num_clients(), 1);
}

/// Real OS sockets on 127.0.0.1, real clock.
#[test]
fn udp_loopback_roundtrip() {
    let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), ServerConfig::default()).unwrap();
    let server_addr = server.local_addr().unwrap();
    let mut client = Client::connect(server_addr, ClientConfig::default()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut sent = false;
    let mut echoed = None;
    while Instant::now() < deadline && echoed.is_none() {
        let now = Instant::now();
        server.update(now);
        while let Some(e) = server.receive() {
            if let ServerEvent::Message(id, ch, m) = e {
                server.send(id, ch, &m).unwrap(); // echo
            }
        }
        client.update(now);
        while let Some(e) = client.receive() {
            if let ClientEvent::Message(Channel::Reliable, m) = e {
                echoed = Some(m);
            }
        }
        if client.is_connected() && !sent {
            client.send(Channel::Reliable, b"ping").unwrap();
            sent = true;
        }
        server.flush(now);
        client.flush(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(echoed.as_deref(), Some(&b"ping"[..]));
    let now = Instant::now();
    client.disconnect(now);
    std::thread::sleep(Duration::from_millis(20));
    server.update(Instant::now());
    assert_eq!(server.num_clients(), 0);
}
