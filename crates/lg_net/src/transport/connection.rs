//! One established connection (after the handshake): the part shared by client and
//! server.
//!
//! Responsibilities:
//! - number outgoing packets and fill in acks for incoming ones (`sequence.rs`);
//! - remember what each sent packet carried, so that when it is acked we can tell the
//!   reliable channel "message 17 arrived" and the user "your ticket 123 arrived";
//! - the two channels (unreliable, reliable-ordered) and packing messages into packets;
//! - RTT and packet-loss estimates;
//! - keepalives and the "no packets for N seconds" timeout.
//!
//! Nothing here touches a socket: `flush` hands finished packets to a callback and
//! `on_payload` takes already-decoded bytes, which keeps this testable on its own.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::codec::ByteWriter;
use super::packet::{self, PayloadHeader};
use super::sequence::{
    Received, ReceivedTracker, SequenceBuffer, sequence_diff, sequence_less_than,
};
use super::{
    Channel, ConnectionConfig, ConnectionStats, MAX_MESSAGE_SIZE, MAX_PACKET_SIZE, SendError,
    SendTicket,
};

/// How many reliable message ids can be "in flight" (sent but not acked). The receiver
/// keeps one slot per id in this window, so this also bounds its memory. Must divide
/// 65 536 so `id % WINDOW` is stable across the `u16` wrap.
pub const RELIABLE_WINDOW: usize = 256;

/// Remembered per sent packet, keyed by its sequence. 1024 packets = 16 s at 64 Hz, far
/// more than the 33-packet ack window, so an entry is never overwritten before we know
/// whether it was acked.
const SENT_BUFFER_SIZE: usize = 1024;

/// Bounds on the "acked" notification queues if the user never drains them.
const MAX_PENDING_ACK_EVENTS: usize = 16_384;

#[derive(Debug)]
struct SentPacket {
    time: Instant,
    acked: bool,
    /// Reliable message ids carried by this packet.
    reliable_ids: Vec<u16>,
    /// Tickets of unreliable messages carried by this packet.
    tickets: Vec<SendTicket>,
}

// ---------------------------------------------------------------------------------------
// Reliable-ordered channel
// ---------------------------------------------------------------------------------------

/// Sending half of the reliable channel.
///
/// Classic "reliable over unreliable" design without separate ack messages: every queued
/// message is (re)included in outgoing packets until a packet that carried it is acked.
/// Messages are numbered with a `u16` id so the receiver can put them back in order and
/// drop duplicates.
#[derive(Debug)]
struct ReliableSender {
    /// Id of `entries[0]`.
    oldest_id: u16,
    /// `None` = already acked but an older one is still pending (gap).
    entries: VecDeque<Option<PendingReliable>>,
    capacity: usize,
}

#[derive(Debug)]
struct PendingReliable {
    data: Vec<u8>,
    ticket: SendTicket,
    last_sent: Option<Instant>,
}

impl ReliableSender {
    fn new(capacity: usize) -> Self {
        Self {
            oldest_id: 0,
            entries: VecDeque::new(),
            capacity: capacity.clamp(1, RELIABLE_WINDOW),
        }
    }

    fn push(&mut self, data: Vec<u8>, ticket: SendTicket) -> Result<(), SendError> {
        // The queue length also caps how far ahead of the oldest unacked id we can get, so
        // the receiver's window can always hold every message we send.
        if self.entries.len() >= self.capacity {
            return Err(SendError::ReliableQueueFull);
        }
        self.entries.push_back(Some(PendingReliable {
            data,
            ticket,
            last_sent: None,
        }));
        Ok(())
    }

    fn is_due(e: &PendingReliable, now: Instant, resend_delay: Duration) -> bool {
        e.last_sent
            .is_none_or(|t| now.saturating_duration_since(t) >= resend_delay)
    }

    fn has_due(&self, now: Instant, resend_delay: Duration) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|e| Self::is_due(e, now, resend_delay))
    }

    /// A packet carrying `id` was acked. Returns the ticket the first time.
    fn ack(&mut self, id: u16) -> Option<SendTicket> {
        let idx = usize::from(id.wrapping_sub(self.oldest_id));
        let ticket = self.entries.get_mut(idx)?.take()?.ticket;
        // Slide the window past everything acked at the front.
        while let Some(None) = self.entries.front() {
            self.entries.pop_front();
            self.oldest_id = self.oldest_id.wrapping_add(1);
        }
        Some(ticket)
    }

    fn len(&self) -> usize {
        self.entries.iter().flatten().count()
    }
}

/// Receiving half of the reliable channel: buffers out-of-order messages, hands them out
/// strictly in id order, drops duplicates.
#[derive(Debug)]
struct ReliableReceiver {
    next_id: u16,
    /// Slot `id % RELIABLE_WINDOW`.
    slots: Vec<Option<Vec<u8>>>,
}

impl ReliableReceiver {
    fn new() -> Self {
        Self {
            next_id: 0,
            slots: (0..RELIABLE_WINDOW).map(|_| None).collect(),
        }
    }

    fn insert(&mut self, id: u16, data: &[u8]) {
        // Distance ahead of the next id we are waiting for. Already-delivered (older) ids
        // wrap around to a huge number and are rejected along with ids too far ahead,
        // which an honest sender never produces.
        let ahead = usize::from(id.wrapping_sub(self.next_id));
        if ahead >= RELIABLE_WINDOW {
            return;
        }
        let slot = &mut self.slots[usize::from(id) % RELIABLE_WINDOW];
        if slot.is_none() {
            *slot = Some(data.to_vec());
        }
    }

    /// Next in-order message, if it has arrived.
    fn pop(&mut self) -> Option<Vec<u8>> {
        let m = self.slots[usize::from(self.next_id) % RELIABLE_WINDOW].take()?;
        self.next_id = self.next_id.wrapping_add(1);
        Some(m)
    }
}

// ---------------------------------------------------------------------------------------
// RTT
// ---------------------------------------------------------------------------------------

/// Smoothed round-trip time, the way TCP does it (RFC 6298): an exponential moving average
/// of samples plus a moving average of how much samples deviate (the "variance").
///
/// A sample is "time between sending packet N and receiving the first packet that acks
/// N". That includes how long the peer waited before sending something back (up to one
/// of its ticks), which is fine: it is the delay the game actually experiences.
#[derive(Debug, Clone, Copy, Default)]
struct RttEstimator {
    srtt: Option<f64>,
    rttvar: f64,
}

impl RttEstimator {
    fn sample(&mut self, rtt: Duration) {
        let r = rtt.as_secs_f64();
        match self.srtt {
            None => {
                self.srtt = Some(r);
                self.rttvar = r / 2.0;
            }
            Some(s) => {
                self.rttvar = 0.75 * self.rttvar + 0.25 * (s - r).abs();
                self.srtt = Some(0.875 * s + 0.125 * r);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct Connection {
    pub session: u64,
    cfg: ConnectionConfig,
    next_seq: u16,
    received: ReceivedTracker,
    sent: SequenceBuffer<SentPacket>,
    rel_send: ReliableSender,
    rel_recv: ReliableReceiver,
    unreliable: Vec<(SendTicket, Vec<u8>)>,
    next_ticket: u64,
    acked_tickets: VecDeque<SendTicket>,
    acked_packets: VecDeque<u16>,
    rtt: RttEstimator,
    /// Packets older than this have been classified as acked or lost.
    loss_cursor: u16,
    loss: f64,
    last_send: Instant,
    last_recv: Instant,
    /// We received data the peer will want acked soon.
    ack_owed: bool,
    stats: ConnectionStats,
}

impl Connection {
    pub fn new(session: u64, cfg: ConnectionConfig, now: Instant) -> Self {
        Self {
            session,
            rel_send: ReliableSender::new(cfg.reliable_send_queue),
            cfg,
            next_seq: 0,
            received: ReceivedTracker::default(),
            sent: SequenceBuffer::new(SENT_BUFFER_SIZE),
            rel_recv: ReliableReceiver::new(),
            unreliable: Vec::new(),
            next_ticket: 0,
            acked_tickets: VecDeque::new(),
            acked_packets: VecDeque::new(),
            rtt: RttEstimator::default(),
            loss_cursor: 0,
            loss: 0.0,
            last_send: now,
            last_recv: now,
            ack_owed: false,
            stats: ConnectionStats::default(),
        }
    }

    pub fn timed_out(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_recv) > self.cfg.timeout
    }

    /// Queue a message. It goes out on the next [`flush`](Self::flush).
    pub fn send(&mut self, channel: Channel, data: &[u8]) -> Result<SendTicket, SendError> {
        if data.len() > MAX_MESSAGE_SIZE {
            return Err(SendError::MessageTooLarge {
                size: data.len(),
                max: MAX_MESSAGE_SIZE,
            });
        }
        let ticket = SendTicket(self.next_ticket);
        match channel {
            Channel::Reliable => self.rel_send.push(data.to_vec(), ticket)?,
            Channel::Unreliable => self.unreliable.push((ticket, data.to_vec())),
        }
        self.next_ticket += 1;
        Ok(ticket)
    }

    pub fn stats(&self) -> ConnectionStats {
        let mut s = self.stats;
        s.rtt = Duration::from_secs_f64(self.rtt.srtt.unwrap_or(0.0));
        s.rtt_variance = Duration::from_secs_f64(self.rtt.rttvar);
        s.packet_loss = self.loss as f32;
        s.reliable_pending = self.rel_send.len();
        s
    }

    pub fn drain_acked(&mut self) -> std::collections::vec_deque::Drain<'_, SendTicket> {
        self.acked_tickets.drain(..)
    }

    pub fn drain_acked_packets(&mut self) -> std::collections::vec_deque::Drain<'_, u16> {
        self.acked_packets.drain(..)
    }

    /// How long to wait for an ack before re-sending a reliable message: a bit more than
    /// one round trip (RTT + 4 x variance, as TCP), clamped to sane bounds. Too short =
    /// wasted bandwidth on duplicates; too long = slow recovery from loss.
    fn resend_delay(&self) -> Duration {
        let secs = match self.rtt.srtt {
            Some(s) => s + 4.0 * self.rtt.rttvar,
            None => 0.1,
        };
        Duration::from_secs_f64(secs).clamp(self.cfg.min_resend_delay, Duration::from_secs(1))
    }

    /// Build and hand out packets for everything queued: due reliable messages first (they
    /// are usually small and must not starve), then unreliable ones. If nothing is queued,
    /// sends a bare ack/keepalive packet when acks are owed or the link has been quiet for
    /// `keepalive_interval`.
    ///
    /// At most `max_packets_per_flush` packets are produced; unreliable messages that did
    /// not fit are dropped (they are "latest wins" data, and next tick brings fresher
    /// data), reliable ones stay queued.
    pub fn flush(&mut self, now: Instant, out: &mut dyn FnMut(&[u8])) {
        let resend_delay = self.resend_delay();
        let mut packets = 0;
        let mut unrel = std::mem::take(&mut self.unreliable).into_iter().peekable();
        while packets < self.cfg.max_packets_per_flush {
            let reliable_due = self.rel_send.has_due(now, resend_delay);
            let idle = now.saturating_duration_since(self.last_send) >= self.cfg.keepalive_interval;
            let must_send =
                reliable_due || unrel.peek().is_some() || (packets == 0 && (self.ack_owed || idle));
            if !must_send {
                break;
            }
            let seq = self.next_seq;
            let (ack, ack_bits) = self.received.ack_header();
            let mut w = ByteWriter::with_limit(MAX_PACKET_SIZE);
            packet::begin_payload(
                &mut w,
                &PayloadHeader {
                    session: self.session,
                    sequence: seq,
                    ack,
                    ack_bits,
                },
            )
            .expect("header fits in an empty packet");
            let mut record = SentPacket {
                time: now,
                acked: false,
                reliable_ids: Vec::new(),
                tickets: Vec::new(),
            };

            // Reliable, oldest first.
            let oldest = self.rel_send.oldest_id;
            for (i, e) in self.rel_send.entries.iter_mut().enumerate() {
                let Some(e) = e else { continue };
                if !ReliableSender::is_due(e, now, resend_delay) {
                    continue;
                }
                let id = oldest.wrapping_add(i as u16);
                if packet::write_message(&mut w, Channel::Reliable, id, &e.data).is_err() {
                    break; // packet full; the rest go in the next packet
                }
                if e.last_sent.is_some() {
                    self.stats.reliable_resends += 1;
                }
                e.last_sent = Some(now);
                record.reliable_ids.push(id);
            }
            // Unreliable, in send order.
            while let Some((_, data)) = unrel.peek() {
                if packet::write_message(&mut w, Channel::Unreliable, 0, data).is_err() {
                    break;
                }
                let (ticket, _) = unrel.next().expect("peeked");
                record.tickets.push(ticket);
            }

            let bytes = w.into_vec();
            out(&bytes);
            self.stats.packets_sent += 1;
            self.stats.bytes_sent += bytes.len() as u64;
            self.sent.insert(seq, record);
            self.next_seq = seq.wrapping_add(1);
            self.last_send = now;
            self.ack_owed = false;
            packets += 1;
        }
        let dropped = unrel.count();
        self.stats.unreliable_dropped += dropped as u64;
    }

    /// Handle a payload packet whose session already matched. Delivered messages go to
    /// `deliver` in order: unreliable ones as they come, reliable ones only in id order.
    /// Returns `false` if the packet was dropped (malformed, duplicate, too old).
    pub fn on_payload(
        &mut self,
        now: Instant,
        header: &PayloadHeader,
        messages: &[u8],
        deliver: &mut dyn FnMut(Channel, Vec<u8>),
    ) -> bool {
        let mut parsed = Vec::new();
        // Validate everything before changing any state: a malformed packet has no effect.
        if packet::parse_messages(messages, &mut parsed).is_err() {
            return false;
        }
        match self.received.insert(header.sequence) {
            Received::New => {}
            Received::Duplicate | Received::TooOld => {
                self.stats.packets_dropped += 1;
                return false;
            }
        }
        self.last_recv = now;
        self.stats.packets_received += 1;
        self.stats.bytes_received += (packet::PAYLOAD_HEADER_SIZE + messages.len()) as u64;
        if !parsed.is_empty() {
            self.ack_owed = true;
        }

        self.process_acks(now, header.ack, header.ack_bits);

        for m in parsed.drain(..) {
            match m.channel {
                Channel::Unreliable => deliver(Channel::Unreliable, m.data.to_vec()),
                Channel::Reliable => self.rel_recv.insert(m.id, m.data),
            }
        }
        while let Some(m) = self.rel_recv.pop() {
            deliver(Channel::Reliable, m);
        }
        true
    }

    fn process_acks(&mut self, now: Instant, ack: u16, ack_bits: u32) {
        // Ignore acks for packets we have not sent yet (garbage or a malicious peer).
        let behind = sequence_diff(self.next_seq, ack);
        if behind <= 0 || behind as usize > SENT_BUFFER_SIZE {
            return;
        }
        self.on_acked(now, ack, true);
        for i in 0..32u16 {
            if ack_bits & (1 << i) != 0 {
                self.on_acked(now, ack.wrapping_sub(i + 1), false);
            }
        }
        self.update_loss(ack);
    }

    fn on_acked(&mut self, now: Instant, seq: u16, newest: bool) {
        let Some(p) = self.sent.get_mut(seq) else {
            return;
        };
        if p.acked {
            return;
        }
        p.acked = true;
        // Only the newest ack gives a clean RTT sample; packets acked via ack_bits were
        // received earlier and acked late, which would inflate the estimate.
        let rtt = newest.then(|| now.saturating_duration_since(p.time));
        let ids = std::mem::take(&mut p.reliable_ids);
        let tickets = std::mem::take(&mut p.tickets);
        if let Some(r) = rtt {
            self.rtt.sample(r);
        }
        self.stats.packets_acked += 1;
        push_bounded(&mut self.acked_packets, seq);
        for id in ids {
            if let Some(t) = self.rel_send.ack(id) {
                push_bounded(&mut self.acked_tickets, t);
            }
        }
        for t in tickets {
            push_bounded(&mut self.acked_tickets, t);
        }
    }

    /// Packet loss: once the peer's ack has moved more than 32 past a packet, the ack bits
    /// can never mention it again, so if it was not acked by then it is lost for good.
    /// Each such verdict feeds an exponential moving average (~last 100 packets).
    fn update_loss(&mut self, ack: u16) {
        let horizon = ack.wrapping_sub(32);
        // Start from the window edge if we fell far behind (e.g. long gap).
        if sequence_diff(horizon, self.loss_cursor) > SENT_BUFFER_SIZE as i32 {
            self.loss_cursor = horizon.wrapping_sub(SENT_BUFFER_SIZE as u16);
        }
        while sequence_less_than(self.loss_cursor, horizon) {
            if let Some(p) = self.sent.get(self.loss_cursor) {
                let lost = if p.acked { 0.0 } else { 1.0 };
                if !p.acked {
                    self.stats.packets_lost += 1;
                }
                self.loss += (lost - self.loss) * 0.01;
            }
            self.loss_cursor = self.loss_cursor.wrapping_add(1);
        }
    }
}

fn push_bounded<T>(q: &mut VecDeque<T>, v: T) {
    if q.len() >= MAX_PENDING_ACK_EVENTS {
        q.pop_front();
    }
    q.push_back(v);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::packet::Packet;

    fn pair() -> (Connection, Connection, Instant) {
        let now = Instant::now();
        let cfg = ConnectionConfig::default();
        (
            Connection::new(1, cfg, now),
            Connection::new(1, cfg, now),
            now,
        )
    }

    /// Move all packets from `a` to `b` (optionally dropping some), return delivered.
    fn pump(
        a: &mut Connection,
        b: &mut Connection,
        now: Instant,
        drop: impl Fn(usize) -> bool,
    ) -> Vec<(Channel, Vec<u8>)> {
        let mut pkts = Vec::new();
        a.flush(now, &mut |p| pkts.push(p.to_vec()));
        let mut got = Vec::new();
        for (i, p) in pkts.iter().enumerate() {
            if drop(i) {
                continue;
            }
            let Packet::Payload { header, messages } = packet::decode(p).unwrap() else {
                panic!()
            };
            b.on_payload(now, &header, messages, &mut |c, m| got.push((c, m)));
        }
        got
    }

    #[test]
    fn reliable_resent_until_acked() {
        let (mut a, mut b, mut now) = pair();
        let t = a.send(Channel::Reliable, b"hello").unwrap();
        // First copy lost.
        assert!(pump(&mut a, &mut b, now, |_| true).is_empty());
        now += Duration::from_millis(50);
        assert!(
            pump(&mut a, &mut b, now, |_| false).is_empty(),
            "not due yet"
        );
        now += Duration::from_millis(60);
        let got = pump(&mut a, &mut b, now, |_| false);
        assert_eq!(got, vec![(Channel::Reliable, b"hello".to_vec())]);
        assert_eq!(a.stats().reliable_resends, 1);
        // b acks; a learns ticket t was delivered.
        now += Duration::from_millis(10);
        pump(&mut b, &mut a, now, |_| false);
        assert_eq!(a.drain_acked().collect::<Vec<_>>(), vec![t]);
        assert_eq!(a.stats().reliable_pending, 0);
        assert!(a.stats().rtt > Duration::ZERO);
    }

    #[test]
    fn packs_many_messages_and_splits_packets() {
        let (mut a, mut b, now) = pair();
        for i in 0..10u8 {
            a.send(Channel::Unreliable, &[i; 500]).unwrap();
        }
        let mut n = 0;
        a.flush(now, &mut |p| {
            assert!(p.len() <= MAX_PACKET_SIZE);
            n += 1;
        });
        assert_eq!(n, 5, "two 500-byte messages per 1200-byte packet");
        let _ = &mut b;
    }

    #[test]
    fn reliable_queue_bound_and_size_limit() {
        let (mut a, _, _) = pair();
        assert!(matches!(
            a.send(Channel::Unreliable, &vec![0; MAX_MESSAGE_SIZE + 1]),
            Err(SendError::MessageTooLarge { .. })
        ));
        a.send(Channel::Reliable, &vec![0; MAX_MESSAGE_SIZE])
            .unwrap();
        for _ in 1..a.cfg.reliable_send_queue {
            a.send(Channel::Reliable, b"x").unwrap();
        }
        assert_eq!(
            a.send(Channel::Reliable, b"x"),
            Err(SendError::ReliableQueueFull)
        );
    }
}
