//! CPU copies of the auto exposure math in `shaders/exposure_common.glsl`,
//! `denoise_composite.comp` (metering) and `exposure_adapt.comp` (average, adaptation),
//! with tests. Change both sides together; `constants_match_the_shader` reads the GLSL.

/// Bins of the luminance histogram. 64 = one bin per invocation of the composite's 8x8
/// workgroup and of the adapt pass's single workgroup (each invocation owns one bin).
pub const HISTOGRAM_BINS: usize = 64;
/// log2 of the darkest luminance the histogram tells apart (bin 0 also takes everything
/// darker, black included). 2^-16 is far below anything a lit level shows.
pub const HISTOGRAM_MIN_LOG2: f32 = -16.0;
/// log2 of the brightest luminance (the last bin takes everything brighter: the sun disk).
pub const HISTOGRAM_MAX_LOG2: f32 = 8.0;
/// Integer units of metering weight per pixel at full weight. The histogram counts with
/// `atomicAdd` on `uint`s (there is no portable float atomic), so weights are fixed point:
/// 64 units = weight 1. A 4K frame is 8.3 M pixels x 64 = 530 M units: no overflow.
pub const WEIGHT_UNITS: u32 = 64;
/// Same as `lg_engine::exposure::CALIBRATION_LUMINANCE`: the luminance that meters EV 0.
pub const CALIBRATION_LUMINANCE: f32 = 0.6;
/// Longest frame time (seconds) one adaptation step takes: a hitch (loading, a debugger
/// break) must not jump the exposure all the way at once.
pub const MAX_ADAPT_DT: f32 = 0.25;

/// Which pixels count (same order as the shader's `METERING_*` and
/// `lg_engine::Metering`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Metering {
    /// Every pixel the same.
    Average,
    /// The screen center more, the corners about a quarter.
    #[default]
    CenterWeighted,
}

/// Width of one bin in EV (stops).
#[must_use]
pub fn bin_width() -> f32 {
    (HISTOGRAM_MAX_LOG2 - HISTOGRAM_MIN_LOG2) / HISTOGRAM_BINS as f32
}

/// The bin a pixel of linear `luminance` falls into (`exposure_bin` in the shader).
/// Non-finite or non-positive luminance goes to bin 0 (as black).
#[must_use]
pub fn luminance_bin(luminance: f32) -> usize {
    if luminance.is_nan() || luminance <= 0.0 {
        return 0;
    }
    let t = (luminance.log2() - HISTOGRAM_MIN_LOG2) / (HISTOGRAM_MAX_LOG2 - HISTOGRAM_MIN_LOG2);
    ((t * HISTOGRAM_BINS as f32).floor().max(0.0) as usize).min(HISTOGRAM_BINS - 1)
}

/// log2 luminance at the middle of `bin`.
#[must_use]
pub fn bin_center_log2(bin: usize) -> f32 {
    HISTOGRAM_MIN_LOG2 + (bin as f32 + 0.5) * bin_width()
}

/// Metering weight of the pixel at `uv` (0..1 across the image, y down) of an image with
/// `aspect` = width / height, in [`WEIGHT_UNITS`] (`exposure_weight` in the shader).
///
/// Center-weighted: `0.25 + 0.75 exp(-2 r^2)`, r = distance from the center in units of
/// half the image height (so the falloff is round, not stretched by the aspect ratio): 1
/// at the center, ~0.35 at the top and bottom edges, ~0.25 in the corners. The corners
/// still count, so a bright window in the corner of a dark room is not ignored entirely.
#[must_use]
pub fn metering_weight(metering: Metering, uv: [f32; 2], aspect: f32) -> u32 {
    match metering {
        Metering::Average => WEIGHT_UNITS,
        Metering::CenterWeighted => {
            let x = (uv[0] - 0.5) * 2.0 * aspect;
            let y = (uv[1] - 0.5) * 2.0;
            let w = 0.25 + 0.75 * (-2.0 * (x * x + y * y)).exp();
            (w * WEIGHT_UNITS as f32).round() as u32
        }
    }
}

/// Mean log2 luminance of the histogram between the `low` and `high` percentiles of its
/// total weight (0..100): the darkest `low`% and everything above `high`% are left out,
/// a bin straddling a cut counts with the part inside. `None` for an empty histogram.
/// With `low == high` the result is that percentile's bin (a median-like meter).
#[must_use]
pub fn histogram_mean_log2(histogram: &[u32], low: f32, high: f32) -> Option<f32> {
    let total: f64 = histogram.iter().map(|&c| f64::from(c)).sum();
    if total <= 0.0 {
        return None;
    }
    let lo = total * f64::from(low.clamp(0.0, 100.0)) / 100.0;
    let hi =
        total * f64::from(high.clamp(0.0, 100.0)).max(f64::from(low.clamp(0.0, 100.0))) / 100.0;
    let mut below = 0.0;
    let mut sum = 0.0;
    let mut count = 0.0;
    let mut at_lo = None;
    for (bin, &c) in histogram.iter().enumerate() {
        let c = f64::from(c);
        let inside = (below + c).clamp(lo, hi) - below.clamp(lo, hi);
        sum += inside * f64::from(bin_center_log2(bin));
        count += inside;
        if at_lo.is_none() && c > 0.0 && below + c >= lo {
            at_lo = Some(bin);
        }
        below += c;
    }
    if count > 0.0 {
        Some((sum / count) as f32)
    } else {
        at_lo.map(bin_center_log2)
    }
}

/// The meter's reading in EV: how many stops brighter than [`CALIBRATION_LUMINANCE`].
#[must_use]
pub fn metered_ev(mean_log2: f32) -> f32 {
    mean_log2 - CALIBRATION_LUMINANCE.log2()
}

/// One step of eye adaptation: move `current` toward `target` by the fraction
/// `1 - exp(-dt * speed)`, with `speed_up` when the scene got brighter (target above) and
/// `speed_down` when it got darker. Exponential, so frame-rate independent: two steps of
/// `dt` land exactly where one step of `2 dt` does (`(1-a)^2 = exp(-2 dt speed)`). `dt` is
/// clamped to [`MAX_ADAPT_DT`].
#[must_use]
pub fn adapt(current: f32, target: f32, dt: f32, speed_up: f32, speed_down: f32) -> f32 {
    let speed = if target > current {
        speed_up
    } else {
        speed_down
    };
    let dt = dt.clamp(0.0, MAX_ADAPT_DT);
    current + (target - current) * (1.0 - (-dt * speed.max(0.0)).exp())
}

/// The multiplier applied before the tone mapping: `exposure * 2^(compensation - ev)`.
/// At EV 0 and no compensation it is the manual exposure itself.
#[must_use]
pub fn exposure_multiplier(exposure: f32, compensation: f32, ev: f32) -> f32 {
    exposure * (compensation - ev).exp2()
}

/// The target EV for a frame: the meter's reading clamped to the allowed range; an empty
/// histogram (nothing metered, e.g. a debug view) keeps `current`.
#[must_use]
pub fn target_ev(mean_log2: Option<f32>, current: f32, min_ev: f32, max_ev: f32) -> f32 {
    mean_log2.map_or(current, |m| metered_ev(m).clamp(min_ev, max_ev))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_the_shader() {
        let glsl = include_str!("../../../../shaders/exposure_common.glsl");
        let has = |s: &str| assert!(glsl.contains(s), "exposure_common.glsl lacks `{s}`");
        has(&format!("const uint EXPOSURE_BINS = {HISTOGRAM_BINS}u;"));
        has(&format!(
            "const float EXPOSURE_MIN_LOG2 = {:.1};",
            HISTOGRAM_MIN_LOG2
        ));
        has(&format!(
            "const float EXPOSURE_MAX_LOG2 = {:.1};",
            HISTOGRAM_MAX_LOG2
        ));
        has(&format!(
            "const float EXPOSURE_WEIGHT_UNITS = {WEIGHT_UNITS}.0;"
        ));
        has(&format!(
            "const float EXPOSURE_CALIBRATION = {CALIBRATION_LUMINANCE};"
        ));
        has(&format!("const float EXPOSURE_MAX_DT = {MAX_ADAPT_DT};"));
    }

    #[test]
    fn bins_cover_the_range_in_order() {
        assert_eq!(luminance_bin(0.0), 0);
        assert_eq!(luminance_bin(-1.0), 0);
        assert_eq!(luminance_bin(f32::NAN), 0);
        assert_eq!(luminance_bin(1e-30), 0);
        assert_eq!(luminance_bin(f32::INFINITY), HISTOGRAM_BINS - 1);
        assert_eq!(luminance_bin(1e9), HISTOGRAM_BINS - 1);
        // 2^0 = 1 is 16 stops above the bottom of a 24-stop range: bin 16/24 * 64.
        assert_eq!(luminance_bin(1.0), 42);
        // Monotonic, and every bin's center maps back to that bin.
        let mut last = 0;
        for i in 0..2000 {
            let l = (HISTOGRAM_MIN_LOG2 - 1.0 + i as f32 * 0.0135).exp2();
            let b = luminance_bin(l);
            assert!(b >= last);
            last = b;
        }
        for bin in 0..HISTOGRAM_BINS {
            assert_eq!(luminance_bin(bin_center_log2(bin).exp2()), bin);
        }
        assert!((bin_width() - 0.375).abs() < 1e-6);
    }

    #[test]
    fn center_weighting_favors_the_center() {
        let aspect = 16.0 / 9.0;
        assert_eq!(
            metering_weight(Metering::Average, [0.0, 0.0], aspect),
            WEIGHT_UNITS
        );
        assert_eq!(
            metering_weight(Metering::Average, [0.5, 0.5], aspect),
            WEIGHT_UNITS
        );
        let center = metering_weight(Metering::CenterWeighted, [0.5, 0.5], aspect);
        let edge = metering_weight(Metering::CenterWeighted, [0.5, 0.0], aspect);
        let corner = metering_weight(Metering::CenterWeighted, [0.0, 0.0], aspect);
        assert_eq!(center, WEIGHT_UNITS);
        assert!(edge < center / 2, "{edge}");
        assert!(corner < edge && corner >= WEIGHT_UNITS / 4, "{corner}");
        // Round: the same distance left/right and up/down weighs the same.
        let right = metering_weight(Metering::CenterWeighted, [0.5 + 0.25 / aspect, 0.5], aspect);
        let down = metering_weight(Metering::CenterWeighted, [0.5, 0.75], aspect);
        assert_eq!(right, down);
    }

    #[test]
    fn percentile_window_mean() {
        let mut h = [0u32; HISTOGRAM_BINS];
        assert_eq!(histogram_mean_log2(&h, 50.0, 90.0), None);
        // One bin: the mean is its center whatever the window.
        h[30] = 100;
        assert_eq!(
            histogram_mean_log2(&h, 50.0, 90.0),
            Some(bin_center_log2(30))
        );
        assert_eq!(
            histogram_mean_log2(&h, 0.0, 100.0),
            Some(bin_center_log2(30))
        );
        // Half black (bin 0), half bin 40: the full window averages both; the window
        // 50..90 skips the dark half entirely.
        let mut h = [0u32; HISTOGRAM_BINS];
        h[0] = 500;
        h[40] = 500;
        let full = histogram_mean_log2(&h, 0.0, 100.0).unwrap();
        assert!((full - (bin_center_log2(0) + bin_center_log2(40)) / 2.0).abs() < 1e-5);
        assert_eq!(
            histogram_mean_log2(&h, 50.0, 90.0),
            Some(bin_center_log2(40))
        );
        // A bright outlier above the high cut (the sun) does not move the mean.
        let mut h = [0u32; HISTOGRAM_BINS];
        h[20] = 950;
        h[63] = 50;
        assert_eq!(
            histogram_mean_log2(&h, 0.0, 90.0),
            Some(bin_center_log2(20))
        );
        // Straddling bins count with the part inside the window.
        let mut h = [0u32; HISTOGRAM_BINS];
        h[1..=4].fill(10);
        // Cumulative 0-10 bin 1, 10-20 bin 2, 20-30 bin 3, 30-40 bin 4. Window 10..30
        // (25%..75%) = bins 2 and 3 equally.
        let m = histogram_mean_log2(&h, 25.0, 75.0).unwrap();
        assert!((m - (bin_center_log2(2) + bin_center_log2(3)) / 2.0).abs() < 1e-5);
        // Window 15..25 (37.5%..62.5%) = half of bin 2 and half of bin 3: the same mean.
        let m = histogram_mean_log2(&h, 37.5, 62.5).unwrap();
        assert!((m - (bin_center_log2(2) + bin_center_log2(3)) / 2.0).abs() < 1e-5);
        // low == high: the bin at that percentile.
        assert_eq!(
            histogram_mean_log2(&h, 60.0, 60.0),
            Some(bin_center_log2(3))
        );
    }

    #[test]
    fn adaptation_is_frame_rate_independent() {
        let (start, target) = (-3.0, 1.0);
        let run = |fps: u32, secs: f32| {
            let dt = 1.0 / fps as f32;
            let mut ev = start;
            for _ in 0..(fps as f32 * secs).round() as u32 {
                ev = adapt(ev, target, dt, 3.0, 1.0);
            }
            ev
        };
        let at30 = run(30, 0.5);
        let at60 = run(60, 0.5);
        let at144 = run(144, 0.5);
        assert!((at30 - at60).abs() < 1e-4, "{at30} {at60}");
        assert!((at60 - at144).abs() < 1e-4, "{at60} {at144}");
        // Exactly the closed form: target + (start - target) exp(-speed t).
        let exact = target + (start - target) * (-3.0f32 * 0.5).exp();
        assert!((at60 - exact).abs() < 1e-4);
        // Toward brighter uses speed_up, toward darker speed_down.
        let up = adapt(0.0, 1.0, 0.1, 3.0, 1.0);
        let down = adapt(0.0, -1.0, 0.1, 3.0, 1.0);
        assert!(up > -down, "brightening is faster: {up} vs {down}");
        // Never overshoots; a hitch is clamped.
        assert!(adapt(0.0, 1.0, 100.0, 3.0, 1.0) < 1.0);
        assert_eq!(
            adapt(0.0, 1.0, 100.0, 3.0, 1.0),
            adapt(0.0, 1.0, MAX_ADAPT_DT, 3.0, 1.0)
        );
        assert_eq!(adapt(0.5, 0.5, 0.016, 3.0, 1.0), 0.5);
    }

    #[test]
    fn target_is_clamped_and_multiplier_matches_manual_at_ev_zero() {
        // A scene at the calibration luminance meters EV 0 and gets the manual exposure.
        let calib = CALIBRATION_LUMINANCE.log2();
        assert_eq!(metered_ev(calib), 0.0);
        assert_eq!(exposure_multiplier(0.6, 0.0, 0.0), 0.6);
        // A scene 8x darker meters -3; with min_ev -2 it is corrected only by 2 stops.
        let dark = calib - 3.0;
        assert_eq!(target_ev(Some(dark), 0.0, -2.0, 1.0), -2.0);
        assert!((exposure_multiplier(0.6, 0.0, -2.0) - 2.4).abs() < 1e-6);
        // Compensation: +1 EV doubles.
        assert!((exposure_multiplier(0.6, 1.0, -2.0) - 4.8).abs() < 1e-6);
        // Locked: min == max gives that EV whatever the scene.
        assert_eq!(target_ev(Some(calib + 5.0), 0.0, 0.5, 0.5), 0.5);
        assert_eq!(target_ev(Some(calib - 5.0), 0.0, 0.5, 0.5), 0.5);
        // Nothing metered: keep the current EV.
        assert_eq!(target_ev(None, -1.25, -2.0, 1.0), -1.25);
    }
}
