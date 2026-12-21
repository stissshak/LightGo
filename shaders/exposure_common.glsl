// Auto exposure (eye adaptation, docs/learn/30): the luminance histogram's constants and
// helpers, shared by the composite (which meters every pixel it tone maps) and
// exposure_adapt.comp (which turns the histogram into an exposure). CPU copies and tests:
// crates/lg_render/src/exposure/math.rs (a test checks the constants below).
//
// The histogram counts pixels by log2 luminance: 64 bins of 0.375 EV from 2^-16 to 2^8.
// Why log2? Brightness is perceived (and exposure is set) in ratios, stops: a scene going
// from 0.01 to 0.02 is as much "one stop brighter" as one going from 1 to 2. Equal bins in
// log2 give every stop the same resolution.

#ifndef EXPOSURE_COMMON_GLSL
#define EXPOSURE_COMMON_GLSL

const uint EXPOSURE_BINS = 64u;
const float EXPOSURE_MIN_LOG2 = -16.0;
const float EXPOSURE_MAX_LOG2 = 8.0;
// Integer units of metering weight at full weight (the histogram is uint atomics).
const float EXPOSURE_WEIGHT_UNITS = 64.0;
// The luminance that meters EV 0 (lg_engine::exposure::CALIBRATION_LUMINANCE).
const float EXPOSURE_CALIBRATION = 0.6;
// Longest step (seconds) one adaptation takes (a hitch must not jump the exposure).
const float EXPOSURE_MAX_DT = 0.25;

// Metering patterns (lg_engine::Metering, exposure::math::Metering).
const uint METERING_AVERAGE = 0u;
const uint METERING_CENTER = 1u;

// The bin of a pixel with linear luminance `l` (non-positive or NaN: bin 0, as black).
uint exposure_bin(float l) {
    if (!(l > 0.0)) {
        return 0u;
    }
    float t = (log2(l) - EXPOSURE_MIN_LOG2) / (EXPOSURE_MAX_LOG2 - EXPOSURE_MIN_LOG2);
    return uint(clamp(floor(t * float(EXPOSURE_BINS)), 0.0, float(EXPOSURE_BINS - 1u)));
}

// log2 luminance at the middle of bin `b`.
float exposure_bin_center(uint b) {
    return EXPOSURE_MIN_LOG2
         + (float(b) + 0.5) * (EXPOSURE_MAX_LOG2 - EXPOSURE_MIN_LOG2) / float(EXPOSURE_BINS);
}

// Metering weight of the pixel at `uv` (0..1, y down) of an image `aspect` wide per unit of
// height, in weight units. Center-weighted: 0.25 + 0.75 exp(-2 r^2), r in half image
// heights from the center (1 at the center, ~0.25 in the corners).
uint exposure_weight(uint metering, vec2 uv, float aspect) {
    if (metering != METERING_CENTER) {
        return uint(EXPOSURE_WEIGHT_UNITS);
    }
    vec2 d = (uv - 0.5) * 2.0 * vec2(aspect, 1.0);
    float w = 0.25 + 0.75 * exp(-2.0 * dot(d, d));
    return uint(round(w * EXPOSURE_WEIGHT_UNITS));
}

#endif
