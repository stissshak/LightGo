//! Frame-time statistics: a rolling window of the last N frame times, and the numbers
//! worth reading from a list of frame times (average, percentiles, 1% low).
//!
//! Why frame *time* (milliseconds) rather than FPS: frame time is what each frame cost, it
//! adds up (2 ms of shadows + 3 ms of denoising = 5 ms), and it is honest about spikes.
//! FPS is `1000 / frame time` averaged over a second, which hides a 100 ms hitch among 59
//! fast frames as "55 FPS". The **1% low** and the **99th percentile** are the numbers
//! that catch those hitches: they describe the slowest frames, the ones a player feels as
//! stutter. See `docs/learn/22-profiling.md`.

/// The last `capacity` frame times (milliseconds), oldest first when read: a ring buffer.
///
/// Why a ring buffer: pushing a new frame overwrites the oldest in O(1) with no allocation
/// after creation (the frame loop must not allocate every frame). [`FrameWindow::iter`]
/// returns the samples in chronological order for the graph.
#[derive(Debug, Clone)]
pub struct FrameWindow {
    samples: Vec<f32>,
    /// Index where the next sample goes (= the oldest one once full).
    next: usize,
    capacity: usize,
}

impl FrameWindow {
    /// Frames the overlay's graph shows: about 4 seconds at 60 FPS, 1.7 s at 144.
    pub const DEFAULT_CAPACITY: usize = 240;

    /// An empty window holding at most `capacity` samples (at least 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            samples: Vec::with_capacity(capacity),
            next: 0,
            capacity,
        }
    }

    /// Add one frame time (ms); drops the oldest if full. Non-finite values are ignored.
    pub fn push(&mut self, ms: f32) {
        if !ms.is_finite() {
            return;
        }
        if self.samples.len() < self.capacity {
            self.samples.push(ms);
        } else {
            self.samples[self.next] = ms;
        }
        self.next = (self.next + 1) % self.capacity;
    }

    /// Samples held (up to the capacity).
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The newest sample.
    #[must_use]
    pub fn last(&self) -> Option<f32> {
        if self.samples.is_empty() {
            return None;
        }
        let i = (self.next + self.capacity - 1) % self.capacity;
        self.samples.get(i).copied()
    }

    /// Samples from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = f32> + '_ {
        // Not full yet: the buffer is already in order. Full: the oldest is at `next`.
        let split = if self.samples.len() < self.capacity {
            0
        } else {
            self.next
        };
        self.samples[split..]
            .iter()
            .chain(&self.samples[..split])
            .copied()
    }

    /// Statistics of the samples in the window.
    #[must_use]
    pub fn summary(&self) -> Summary {
        let mut sorted = self.samples.clone();
        summarize(&mut sorted)
    }

    pub fn clear(&mut self) {
        self.samples.clear();
        self.next = 0;
    }
}

/// The interesting numbers of a set of frame times, all in milliseconds except
/// [`Summary::fps`] and [`Summary::low_1_fps`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Summary {
    /// Number of frames.
    pub frames: usize,
    pub avg_ms: f32,
    pub min_ms: f32,
    pub max_ms: f32,
    /// Median: half the frames were faster.
    pub p50_ms: f32,
    /// 95% of the frames were at least this fast.
    pub p95_ms: f32,
    /// 99% of the frames were at least this fast: the "1% slowest" begin here.
    pub p99_ms: f32,
    /// Average FPS = frames / total time = `1000 / avg_ms` (not the average of per-frame
    /// FPS values, which overweights fast frames).
    pub fps: f32,
    /// "1% low": the frame rate the slowest 1% of frames ran at, i.e. `1000 /` the
    /// *average* time of the slowest 1% of frames (at least one frame). Benchmark sites
    /// use this or `1000 / p99`; averaging the tail is steadier with few frames.
    pub low_1_fps: f32,
}

/// The [`Summary`] of `frame_ms` (sorted in place). Empty input -> all zeros.
#[must_use]
pub fn summarize(frame_ms: &mut [f32]) -> Summary {
    if frame_ms.is_empty() {
        return Summary::default();
    }
    frame_ms.sort_by(f32::total_cmp);
    let n = frame_ms.len();
    // Sum in f64: thousands of f32 additions lose digits.
    let total: f64 = frame_ms.iter().map(|&x| f64::from(x)).sum();
    let avg = (total / n as f64) as f32;
    // The slowest 1% (rounded up, at least one frame): the tail end of the sorted list.
    let tail = n.div_ceil(100).max(1);
    let tail_avg = frame_ms[n - tail..]
        .iter()
        .map(|&x| f64::from(x))
        .sum::<f64>()
        / tail as f64;
    let fps = |ms: f64| if ms > 0.0 { (1000.0 / ms) as f32 } else { 0.0 };
    Summary {
        frames: n,
        avg_ms: avg,
        min_ms: frame_ms[0],
        max_ms: frame_ms[n - 1],
        p50_ms: percentile(frame_ms, 50.0),
        p95_ms: percentile(frame_ms, 95.0),
        p99_ms: percentile(frame_ms, 99.0),
        fps: fps(f64::from(avg)),
        low_1_fps: fps(tail_avg),
    }
}

/// The `p`-th percentile (0..=100) of `sorted` (ascending), with linear interpolation
/// between the two nearest ranks (the "R-7" / spreadsheet `PERCENTILE.INC` definition):
/// `p = 50` of `[1, 2, 3, 4]` is 2.5. Empty -> 0.
///
/// Why interpolate: with 240 frames, "the 99th percentile" falls between the 238th and
/// 239th values; picking one of them makes the number jump as frames come and go.
#[must_use]
pub fn percentile(sorted: &[f32], p: f64) -> f32 {
    match sorted.len() {
        0 => 0.0,
        1 => sorted[0],
        n => {
            let rank = (p.clamp(0.0, 100.0) / 100.0) * (n - 1) as f64;
            let lo = rank.floor() as usize;
            let hi = (lo + 1).min(n - 1);
            let t = (rank - lo as f64) as f32;
            sorted[lo] + (sorted[hi] - sorted[lo]) * t
        }
    }
}

/// Averages of labeled durations over a refresh period: the overlay's "CPU per phase" and
/// "GPU per pass" numbers. Per-frame values flicker too fast to read, so values are summed
/// for [`PeriodAverages::PERIOD_SECS`] and the averages shown until the next period ends.
#[derive(Debug, Clone, Default)]
pub struct PeriodAverages {
    /// Running sums this period: label, total ms, frames it appeared in.
    sums: Vec<(&'static str, f64, u32)>,
    /// Frames this period (a label missing in some frames still averages per frame).
    frames: u32,
    /// Time accumulated this period, seconds.
    elapsed: f64,
    /// The last finished period's averages (ms per frame), in first-seen order.
    shown: Vec<(&'static str, f32)>,
}

impl PeriodAverages {
    /// How often the displayed numbers change: twice a second is readable.
    pub const PERIOD_SECS: f64 = 0.5;

    /// Add one frame's values (`dt_secs`: the frame's duration, which advances the period).
    pub fn add_frame<'a>(
        &mut self,
        dt_secs: f64,
        values: impl IntoIterator<Item = &'a (&'static str, f32)>,
    ) {
        for &(label, ms) in values {
            match self.sums.iter_mut().find(|(l, _, _)| *l == label) {
                Some(e) => {
                    e.1 += f64::from(ms);
                    e.2 += 1;
                }
                None => self.sums.push((label, f64::from(ms), 1)),
            }
        }
        self.frames += 1;
        self.elapsed += dt_secs;
        if self.elapsed >= Self::PERIOD_SECS {
            self.finish_period();
        }
    }

    /// Publish the current sums as averages now and start a new period.
    pub fn finish_period(&mut self) {
        if self.frames == 0 {
            return;
        }
        self.shown.clear();
        let frames = f64::from(self.frames);
        self.shown.extend(
            self.sums
                .iter()
                .map(|&(label, total, _)| (label, (total / frames) as f32)),
        );
        self.sums.clear();
        self.frames = 0;
        self.elapsed = 0.0;
    }

    /// The last period's averages (ms per frame), in first-seen order.
    #[must_use]
    pub fn shown(&self) -> &[(&'static str, f32)] {
        &self.shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_interpolate_between_ranks() {
        let v = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&v, 0.0), 1.0);
        assert_eq!(percentile(&v, 100.0), 4.0);
        assert_eq!(percentile(&v, 50.0), 2.5);
        // rank = 0.95 * 3 = 2.85 -> 3 + 0.85 * (4 - 3)
        assert!((percentile(&v, 95.0) - 3.85).abs() < 1e-6);
        assert_eq!(percentile(&[7.0], 99.0), 7.0);
        assert_eq!(percentile(&[], 50.0), 0.0);
        // Out-of-range p is clamped.
        assert_eq!(percentile(&v, 150.0), 4.0);
    }

    #[test]
    fn summary_of_steady_frames_with_one_hitch() {
        // 99 frames of 10 ms and one of 100 ms: the average barely moves, the 1% low and
        // the max show the hitch. This is the whole argument for percentiles.
        let mut frames = vec![10.0f32; 99];
        frames.push(100.0);
        let s = summarize(&mut frames);
        assert_eq!(s.frames, 100);
        assert!((s.avg_ms - 10.9).abs() < 1e-4, "{}", s.avg_ms);
        assert_eq!(s.p50_ms, 10.0);
        assert_eq!(s.max_ms, 100.0);
        assert_eq!(s.min_ms, 10.0);
        // The slowest 1% of 100 frames is one frame: 100 ms -> 10 FPS.
        assert!((s.low_1_fps - 10.0).abs() < 1e-4);
        assert!((s.fps - 1000.0 / 10.9).abs() < 0.01);
        // p99 interpolates between the 99th (10 ms) and 100th (100 ms) value.
        assert!(
            (s.p99_ms - (10.0 + 0.01 * 90.0)).abs() < 1e-3,
            "{}",
            s.p99_ms
        );
    }

    #[test]
    fn low_1_averages_the_slowest_percent() {
        // 1000 frames: the slowest 1% is 10 frames, 5 of 50 ms and 5 of 30 ms -> 40 ms.
        let mut frames = vec![5.0f32; 990];
        frames.extend([50.0; 5]);
        frames.extend([30.0; 5]);
        let s = summarize(&mut frames);
        assert!((s.low_1_fps - 25.0).abs() < 1e-3, "{}", s.low_1_fps);
    }

    #[test]
    fn empty_summary_is_zero() {
        assert_eq!(summarize(&mut []), Summary::default());
        assert_eq!(FrameWindow::new(4).summary(), Summary::default());
    }

    #[test]
    fn rolling_window_keeps_the_newest_in_order() {
        let mut w = FrameWindow::new(3);
        assert!(w.is_empty());
        assert_eq!(w.last(), None);
        w.push(1.0);
        w.push(2.0);
        assert_eq!(w.iter().collect::<Vec<_>>(), [1.0, 2.0]);
        w.push(3.0);
        w.push(4.0); // overwrites 1.0
        w.push(f32::NAN); // ignored
        assert_eq!(w.len(), 3);
        assert_eq!(w.iter().collect::<Vec<_>>(), [2.0, 3.0, 4.0]);
        assert_eq!(w.last(), Some(4.0));
        w.push(5.0);
        assert_eq!(w.iter().collect::<Vec<_>>(), [3.0, 4.0, 5.0]);
        let s = w.summary();
        assert_eq!((s.min_ms, s.max_ms, s.p50_ms), (3.0, 5.0, 4.0));
        w.clear();
        assert!(w.is_empty());
    }

    #[test]
    fn window_capacity_is_at_least_one() {
        let mut w = FrameWindow::new(0);
        w.push(1.0);
        w.push(2.0);
        assert_eq!(w.iter().collect::<Vec<_>>(), [2.0]);
        assert_eq!(
            FrameWindow::new(240).capacity(),
            FrameWindow::DEFAULT_CAPACITY
        );
    }

    #[test]
    fn period_averages_publish_every_half_second() {
        let mut p = PeriodAverages::default();
        p.add_frame(0.2, &[("sim", 2.0), ("render", 4.0)]);
        assert!(p.shown().is_empty(), "not published before the period ends");
        // A label missing in a frame counts as 0 for that frame (per-frame average).
        p.add_frame(0.2, &[("sim", 4.0)]);
        p.add_frame(0.2, &[("sim", 6.0), ("render", 2.0)]);
        assert_eq!(p.shown(), &[("sim", 4.0), ("render", 2.0)]);
        // A new period starts empty.
        p.add_frame(0.6, &[("gpu", 1.0)]);
        assert_eq!(p.shown(), &[("gpu", 1.0)]);
    }
}
