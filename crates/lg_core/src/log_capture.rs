//! A ring buffer of recent log lines, so tools can read an app's logs while it runs.
//!
//! The LLM interface (MCP server) has a `get_logs` tool: "what did the engine just
//! complain about?". Terminal output is gone once printed and may not even exist (an app
//! started from an IDE), so the logger installed by [`crate::log_init::init`] *also*
//! copies every line into this buffer. It keeps the last [`CAPACITY`] lines; older ones
//! are dropped (a *ring buffer*: fixed memory, oldest out first), so a long session
//! never grows memory.
//!
//! Each line gets a sequence number, so a caller can ask "only lines after #1234" and
//! notice when lines were dropped in between.
//!
//! The buffer is a global (`static`) because the `log` facade itself is global: any
//! crate's `log::warn!` ends up here, without passing a handle around.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

pub use log::Level;

/// Lines kept.
pub const CAPACITY: usize = 2000;
/// Longer messages are cut (a runaway debug dump must not eat the buffer's memory).
pub const MAX_MESSAGE_BYTES: usize = 4096;

/// One captured log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// 0, 1, 2, ... in capture order, over the whole process lifetime.
    pub seq: u64,
    /// Wall-clock time (milliseconds since 1970). Diagnostics only, never gameplay.
    pub unix_ms: u64,
    pub level: Level,
    /// Usually the module path, e.g. `lg_render::rt`.
    pub target: String,
    pub message: String,
}

/// Which lines [`tail`] returns. `Default` = the last 100 lines of any level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogQuery {
    /// Least severe level included: `Warn` gives warnings and errors.
    pub min_level: Level,
    /// Only targets starting with this (`"lg_render"` matches `lg_render::rt`).
    pub target: Option<String>,
    /// Only lines whose message contains this (case-insensitive).
    pub contains: Option<String>,
    /// Only lines with `seq > after` (for "what's new since last time").
    pub after: Option<u64>,
    /// At most this many (the most recent ones).
    pub lines: usize,
}

impl Default for LogQuery {
    fn default() -> Self {
        Self {
            min_level: Level::Trace,
            target: None,
            contains: None,
            after: None,
            lines: 100,
        }
    }
}

struct Ring {
    lines: VecDeque<LogLine>,
    next_seq: u64,
}

// `Mutex::new` and `VecDeque::new` are `const fn`, so no lazy initialization is needed.
static RING: Mutex<Ring> = Mutex::new(Ring {
    lines: VecDeque::new(),
    next_seq: 0,
});

fn ring() -> std::sync::MutexGuard<'static, Ring> {
    // A panic while holding the lock cannot leave the ring inconsistent (every update is
    // a single push/pop), so a poisoned lock is safe to keep using.
    RING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Add a line (the logger calls this; tests may too). Returns its sequence number.
pub fn push(level: Level, target: &str, message: &str) -> u64 {
    let mut message = message.to_owned();
    if message.len() > MAX_MESSAGE_BYTES {
        let mut cut = MAX_MESSAGE_BYTES;
        while !message.is_char_boundary(cut) {
            cut -= 1;
        }
        message.truncate(cut);
        message.push_str(" [...]");
    }
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let mut r = ring();
    let seq = r.next_seq;
    r.next_seq += 1;
    if r.lines.len() == CAPACITY {
        r.lines.pop_front();
    }
    r.lines.push_back(LogLine {
        seq,
        unix_ms,
        level,
        target: target.to_owned(),
        message,
    });
    seq
}

/// The most recent lines matching `query`, oldest first.
#[must_use]
pub fn tail(query: &LogQuery) -> Vec<LogLine> {
    let needle = query.contains.as_ref().map(|s| s.to_lowercase());
    let r = ring();
    let mut out: Vec<LogLine> = r
        .lines
        .iter()
        .rev()
        // `Level` orders Error < Warn < Info < Debug < Trace (most severe first).
        .filter(|l| l.level <= query.min_level)
        .filter(|l| query.after.is_none_or(|a| l.seq > a))
        .filter(|l| {
            query
                .target
                .as_ref()
                .is_none_or(|t| l.target.starts_with(t.as_str()))
        })
        .filter(|l| {
            needle
                .as_ref()
                .is_none_or(|n| l.message.to_lowercase().contains(n.as_str()))
        })
        .take(query.lines)
        .cloned()
        .collect();
    out.reverse();
    out
}

/// The last `lines` captured lines, oldest first, or nothing if the buffer is busy.
///
/// For the crash reporter (`crate::ship`): a panic hook runs on the panicking thread, and
/// if that thread panicked *while holding* the buffer's lock, [`tail`] would wait for
/// itself forever. `try_lock` gives up instead.
#[must_use]
pub fn try_tail(lines: usize) -> Vec<LogLine> {
    let r = match RING.try_lock() {
        Ok(r) => r,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return Vec::new(),
    };
    let skip = r.lines.len().saturating_sub(lines);
    r.lines.iter().skip(skip).cloned().collect()
}

/// Sequence number the next line will get (= total lines ever captured).
#[must_use]
pub fn next_seq() -> u64 {
    ring().next_seq
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_the_last_lines_and_filters() {
        // The ring is global and tests run in parallel: use our own target and `after`.
        let start = next_seq();
        let t = "ring_test_target";
        for i in 0..(CAPACITY + 10) {
            let level = if i % 10 == 0 {
                Level::Warn
            } else {
                Level::Debug
            };
            push(level, t, &format!("line {i}"));
        }
        let all = tail(&LogQuery {
            target: Some(t.into()),
            lines: usize::MAX,
            ..LogQuery::default()
        });
        assert!(all.len() <= CAPACITY);
        assert_eq!(
            all.last().unwrap().message,
            format!("line {}", CAPACITY + 9)
        );
        assert!(all.windows(2).all(|w| w[0].seq < w[1].seq), "oldest first");

        let warns = tail(&LogQuery {
            min_level: Level::Warn,
            target: Some("ring_test".into()),
            lines: 3,
            after: Some(start),
            ..LogQuery::default()
        });
        assert_eq!(warns.len(), 3);
        assert!(warns.iter().all(|l| l.level == Level::Warn));
        assert_eq!(warns[2].message, format!("line {}", CAPACITY));

        let found = tail(&LogQuery {
            contains: Some("LINE 7".into()),
            target: Some(t.into()),
            lines: 1,
            ..LogQuery::default()
        });
        assert_eq!(found.len(), 1);

        let long = "é".repeat(MAX_MESSAGE_BYTES);
        let seq = push(Level::Info, t, &long);
        let got = tail(&LogQuery {
            after: Some(seq - 1),
            target: Some(t.into()),
            ..LogQuery::default()
        });
        assert!(got[0].message.len() <= MAX_MESSAGE_BYTES + 6);
    }
}
