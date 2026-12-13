//! Sequence numbers and acks (the scheme from Glenn Fiedler's "Reliability and Congestion
//! Avoidance over UDP").
//!
//! Every payload packet carries:
//! - `sequence`: a `u16` that goes up by one per packet we send;
//! - `ack`: the newest sequence we have received from the other side;
//! - `ack_bits`: bit `i` set = we also received `ack - 1 - i` (i in 0..32).
//!
//! So each packet acknowledges the last **33** packets the peer sent. Because every packet
//! repeats this, an ack is only "lost" if ~33 packets in a row are lost: no separate ack
//! packets and no ack-of-ack are needed.
//!
//! `u16` wraps after 65 535 (about 17 minutes at 64 packets/s), so "is A newer than B" must
//! be wrap-aware: we treat the numbers as a circle and say A is newer if it is less than
//! half the circle ahead of B. 65 000 -> 10 is a step *forward* of 546.

/// Wrap-aware "`a` is newer than `b`" for `u16` sequence numbers.
///
/// ```
/// use lg_net::transport::sequence_greater_than;
/// assert!(sequence_greater_than(2, 1));
/// assert!(sequence_greater_than(1, 65_535)); // wrapped
/// assert!(!sequence_greater_than(65_535, 1));
/// ```
pub fn sequence_greater_than(a: u16, b: u16) -> bool {
    const HALF: u16 = 32_768;
    (a > b && a - b <= HALF) || (a < b && b - a > HALF)
}

/// Wrap-aware "`a` is older than `b`".
pub fn sequence_less_than(a: u16, b: u16) -> bool {
    sequence_greater_than(b, a)
}

/// Signed distance `a - b` on the circle, in `-32768..=32767`.
pub fn sequence_diff(a: u16, b: u16) -> i32 {
    a.wrapping_sub(b) as i16 as i32
}

/// Remembers which remote sequences we received, and produces `(ack, ack_bits)` for the
/// packets we send. Also answers "is this packet a duplicate / too old?".
#[derive(Debug, Clone, Default)]
pub struct ReceivedTracker {
    /// `None` until the first packet arrives.
    latest: Option<u16>,
    /// Bit `i` = received `latest - 1 - i`.
    bits: u32,
}

/// What [`ReceivedTracker::insert`] decided about an incoming sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Received {
    /// First time we see it: process the packet.
    New,
    /// Already seen (the network duplicated it): drop it.
    Duplicate,
    /// More than 32 behind the newest: we can no longer tell if it is a duplicate, and its
    /// data is stale anyway. Drop it.
    TooOld,
}

impl ReceivedTracker {
    /// Check `seq` and, if new, record it.
    pub fn insert(&mut self, seq: u16) -> Received {
        let Some(latest) = self.latest else {
            self.latest = Some(seq);
            self.bits = 0;
            return Received::New;
        };
        if seq == latest {
            return Received::Duplicate;
        }
        if sequence_greater_than(seq, latest) {
            // Slide the window forward. The old `latest` becomes bit `shift - 1`.
            let shift = u32::from(seq.wrapping_sub(latest));
            self.bits = if shift > 32 {
                0
            } else {
                // `checked_shl` because `x << 32` on a u32 is an overflow in Rust.
                self.bits.checked_shl(shift).unwrap_or(0) | (1u32 << (shift - 1))
            };
            self.latest = Some(seq);
            return Received::New;
        }
        let back = u32::from(latest.wrapping_sub(seq)); // 1.. (older)
        if back > 32 {
            return Received::TooOld;
        }
        let mask = 1u32 << (back - 1);
        if self.bits & mask != 0 {
            Received::Duplicate
        } else {
            self.bits |= mask;
            Received::New
        }
    }

    /// `(ack, ack_bits)` to put in the next outgoing packet. Before anything was received
    /// this is `(u16::MAX, 0)`... which acks a sequence the peer may really have used, so
    /// callers must only trust acks after the peer has seen one of our packets. We avoid
    /// the problem by starting our own sequences at 0 and having the peer ignore acks for
    /// packets it never sent (see `SentPackets`).
    pub fn ack_header(&self) -> (u16, u32) {
        match self.latest {
            Some(l) => (l, self.bits),
            None => (u16::MAX, 0),
        }
    }
}

/// Fixed-size ring buffer indexed by sequence number (`seq % N`), storing which sequence
/// each slot belongs to so stale entries are never mistaken for current ones.
///
/// Used for "packets I sent and have not heard about yet". Memory is fixed: no matter what
/// the peer does, we hold at most `N` entries.
#[derive(Debug, Clone)]
pub struct SequenceBuffer<T> {
    entries: Vec<Option<(u16, T)>>,
}

impl<T> SequenceBuffer<T> {
    /// `size` must divide 65 536 (a power of two up to 32 768) so `seq % size` stays
    /// consistent when the `u16` wraps.
    pub fn new(size: usize) -> Self {
        assert!(size.is_power_of_two() && size <= 32_768);
        Self {
            entries: (0..size).map(|_| None).collect(),
        }
    }

    fn index(&self, seq: u16) -> usize {
        usize::from(seq) % self.entries.len()
    }

    /// Store `value` for `seq`, replacing whatever was in the slot (an entry `size`
    /// sequences older). Returns the evicted entry.
    pub fn insert(&mut self, seq: u16, value: T) -> Option<(u16, T)> {
        let i = self.index(seq);
        self.entries[i].replace((seq, value))
    }

    pub fn get(&self, seq: u16) -> Option<&T> {
        match &self.entries[self.index(seq)] {
            Some((s, v)) if *s == seq => Some(v),
            _ => None,
        }
    }

    pub fn get_mut(&mut self, seq: u16) -> Option<&mut T> {
        let i = self.index(seq);
        match &mut self.entries[i] {
            Some((s, v)) if *s == seq => Some(v),
            _ => None,
        }
    }

    pub fn remove(&mut self, seq: u16) -> Option<T> {
        let i = self.index(seq);
        match &self.entries[i] {
            Some((s, _)) if *s == seq => self.entries[i].take().map(|(_, v)| v),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_comparison() {
        assert!(sequence_greater_than(1, 0));
        assert!(!sequence_greater_than(0, 1));
        assert!(!sequence_greater_than(5, 5));
        assert!(sequence_greater_than(0, 65_535));
        assert!(sequence_greater_than(10, 65_000));
        assert!(!sequence_greater_than(65_000, 10));
        // Exactly half way is defined as "greater" in one direction only.
        assert!(sequence_greater_than(32_768, 0));
        assert!(!sequence_greater_than(0, 32_768));
        assert!(sequence_less_than(65_535, 0));
        assert_eq!(sequence_diff(2, 65_534), 4);
        assert_eq!(sequence_diff(65_534, 2), -4);
        // Exhaustive-ish: for every a, a+k is greater for k in 1..32768.
        for a in (0u16..=u16::MAX).step_by(997) {
            for k in [1u16, 2, 100, 32_767] {
                assert!(sequence_greater_than(a.wrapping_add(k), a));
                assert!(!sequence_greater_than(a, a.wrapping_add(k)));
            }
        }
    }

    #[test]
    fn ack_bits_basic() {
        let mut t = ReceivedTracker::default();
        assert_eq!(t.ack_header(), (u16::MAX, 0));
        assert_eq!(t.insert(10), Received::New);
        assert_eq!(t.ack_header(), (10, 0));
        assert_eq!(t.insert(12), Received::New); // 11 missing
        assert_eq!(t.ack_header(), (12, 0b10)); // bit0 = 11 (no), bit1 = 10 (yes)
        assert_eq!(t.insert(11), Received::New); // late arrival fills the hole
        assert_eq!(t.ack_header(), (12, 0b11));
        assert_eq!(t.insert(11), Received::Duplicate);
        assert_eq!(t.insert(12), Received::Duplicate);
    }

    #[test]
    fn ack_bits_window_edges_and_wrap() {
        let mut t = ReceivedTracker::default();
        t.insert(65_530);
        // Jump 32 ahead across the wrap: 65530 becomes bit 31.
        let s = 65_530u16.wrapping_add(32);
        assert_eq!(t.insert(s), Received::New);
        assert_eq!(t.ack_header(), (s, 1 << 31));
        // 33 behind is outside the window.
        assert_eq!(t.insert(s.wrapping_sub(33)), Received::TooOld);
        assert_eq!(t.insert(s.wrapping_sub(32)), Received::Duplicate);
        // Jump more than 32 ahead clears everything.
        let s2 = s.wrapping_add(40);
        assert_eq!(t.insert(s2), Received::New);
        assert_eq!(t.ack_header(), (s2, 0));
        // Exactly 33 consecutive packets -> all bits set.
        let mut t = ReceivedTracker::default();
        for i in 0..33u16 {
            t.insert(i.wrapping_add(65_520));
        }
        assert_eq!(t.ack_header(), (32u16.wrapping_add(65_520), u32::MAX));
    }

    #[test]
    fn sequence_buffer() {
        let mut b = SequenceBuffer::new(4);
        b.insert(1, "a");
        assert_eq!(b.get(1), Some(&"a"));
        assert_eq!(b.get(5), None, "same slot, different sequence");
        assert_eq!(b.insert(5, "b"), Some((1, "a")));
        assert_eq!(b.get(1), None);
        assert_eq!(b.remove(5), Some("b"));
        assert_eq!(b.remove(5), None);
    }
}
