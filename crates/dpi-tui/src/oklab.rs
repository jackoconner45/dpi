// Oklab and OKHSL <-> sRGB conversion, ported from packages/tui/src/oklab.ts.
//
// `colors.rs` builds its OKLCH, OKHSL and colour mixing on this. Oklab and OKHSL are Björn
// Ottosson's colour spaces; OKHSL's saturation is relative to the sRGB gamut at each hue and
// lightness. This is a port of his reference implementation
// (https://bottosson.github.io/posts/colorpicker/), Copyright (c) 2021 Björn Ottosson, used under
// the MIT license: permission is hereby granted, free of charge, to any person obtaining a copy of
// this software and associated documentation files, to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute,
// sublicense, and/or sell copies, subject to the condition that the copyright notice and this
// permission notice are included in all copies or substantial portions of the Software. The
// software is provided "as is", without warranty of any kind.
//
// Numerics: Rust's `f64` and V8's doubles implement the same IEEE-754 operations, so the arithmetic
// here agrees with the original exactly except in the last bits of `sin`, `cos` and `cbrt`, where
// the two libms differ. That cannot move a rounded 8-bit channel except on an exact `.5` boundary,
// which the arithmetic here never lands on by accident; the oracle test therefore compares these
// channels exactly and compares raw Oklab channels with `CHANNEL_EPSILON`.

use crate::js_number::{js_hypot, js_max, js_min, js_round};
use crate::terminal_colors::RgbColor;

/// A vector or matrix row in the perceptual space chain.
pub type Vector = [f64; 3];

/// A 3x3 matrix laid out as rows, applied to column vectors.
type Matrix = [Vector; 3];

/// Apply a matrix to a vector: `row[0]*x + row[1]*y + row[2]*z` per row.
fn multiply(matrix: &Matrix, [x, y, z]: Vector) -> Vector {
    [
        matrix[0][0] * x + matrix[0][1] * y + matrix[0][2] * z,
        matrix[1][0] * x + matrix[1][1] * y + matrix[1][2] * z,
        matrix[2][0] * x + matrix[2][1] * y + matrix[2][2] * z,
    ]
}

/// Tolerance the oracle compares raw Oklab/OKLCH/OKHSL channels with.
///
/// The original's transcendental functions (`sin`, `cos`, `cbrt`) come from V8's own fdlibm port
/// while this crate calls the platform libm, so results can differ in the last bit or two. 1e-9 is
/// four orders of magnitude above that noise and far below the 1/510 spacing at which a value
/// rounds to a different 8-bit channel, so every channel-level result is still compared exactly.
pub const CHANNEL_EPSILON: f64 = 1e-9;

const LINEAR_SRGB_TO_LMS: Matrix = [
    [0.4122214694707629, 0.5363325372617349, 0.0514459932675022],
    [0.2119034958178251, 0.6806995506452344, 0.1073969535369405],
    [0.0883024591900564, 0.2817188391361215, 0.6299787016738222],
];
const LMS_TO_LAB: Matrix = [
    [0.210454268309314, 0.793617774702305, -0.0040720430116193],
    [1.9779985324311684, -2.42859224204858, 0.450593709617411],
    [0.0259040424655478, 0.7827717124575296, -0.8086757549230774],
];
const LAB_TO_LMS: Matrix = [
    [1.0, 0.3963377773761749, 0.2158037573099136],
    [1.0, -0.1055613458156586, -0.0638541728258133],
    [1.0, -0.0894841775298119, -1.2914855480194092],
];
const LMS_TO_LINEAR_SRGB: Matrix = [
    [
        4.076_741_636_075_958,
        -3.307_711_539_258_063,
        0.2309699031821043,
    ],
    [
        -1.2684379732850315,
        2.609_757_349_287_688,
        -0.341319376002657,
    ],
    [-0.0041960761386756, -0.7034186179359362, 1.7076146940746117],
];

/// Per sRGB channel (red, green, blue): the (a, b) half-plane where that channel clips first, and
/// the polynomial approximating the maximum saturation there.
const SATURATION_FIT: [([f64; 2], [f64; 5]); 3] = [
    (
        [-1.8817031, -0.80936501],
        [1.19086277, 1.76576728, 0.59662641, 0.75515197, 0.56771245],
    ),
    (
        [1.8144408, -1.19445267],
        [0.73956515, -0.45954404, 0.08285427, 0.12541073, -0.14503204],
    ),
    (
        [0.13110758, 1.81333971],
        [1.35733652, -0.00915799, -1.1513021, -0.50559606, 0.00692167],
    ),
];

const K1: f64 = 0.206;
const K2: f64 = 0.03;
const K3: f64 = (1.0 + K1) / (1.0 + K2);

/// Oklab lightness to OKHSL lightness.
pub fn oklab_to_okhsl_lightness(x: f64) -> f64 {
    let offset = K3 * x - K1;
    0.5 * (offset + (offset * offset + 4.0 * K2 * K3 * x).sqrt())
}

/// OKHSL lightness to Oklab lightness.
fn okhsl_to_oklab_lightness(x: f64) -> f64 {
    (x * x + K1 * x) / (K3 * (x + K2))
}

/// sRGB transfer function: linear to encoded channel, both 0-1.
fn linear_to_srgb(value: f64) -> f64 {
    if value > 0.0031308 {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    } else {
        12.92 * value
    }
}

/// Inverse sRGB transfer function: encoded to linear channel, both 0-1.
fn srgb_to_linear(value: f64) -> f64 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// Oklab `[L, a, b]` to linear sRGB `[r, g, b]` (0-1, may leave the gamut).
pub fn oklab_to_linear_srgb(lab: Vector) -> Vector {
    let lms = multiply(&LAB_TO_LMS, lab);
    multiply(&LMS_TO_LINEAR_SRGB, cube(lms))
}

fn cube(vector: Vector) -> Vector {
    [
        vector[0] * vector[0] * vector[0],
        vector[1] * vector[1] * vector[1],
        vector[2] * vector[2] * vector[2],
    ]
}

/// Linear sRGB `[r, g, b]` (0-1) to Oklab `[L, a, b]`.
fn linear_srgb_to_oklab(rgb: Vector) -> Vector {
    let mixed = multiply(&LINEAR_SRGB_TO_LMS, rgb);
    multiply(
        &LMS_TO_LAB,
        [mixed[0].cbrt(), mixed[1].cbrt(), mixed[2].cbrt()],
    )
}

/// sRGB channels (0-255) to Oklab `[L, a, b]`.
pub fn rgb_to_oklab(rgb: RgbColor) -> Vector {
    linear_srgb_to_oklab([
        srgb_to_linear(rgb.r / 255.0),
        srgb_to_linear(rgb.g / 255.0),
        srgb_to_linear(rgb.b / 255.0),
    ])
}

/// Linear sRGB `[r, g, b]` to sRGB channels, clipping out-of-gamut channels.
pub fn linear_srgb_to_rgb(linear: Vector) -> RgbColor {
    let channel = |value: f64| js_round(js_min(1.0, js_max(0.0, linear_to_srgb(value))) * 255.0);
    RgbColor {
        r: channel(linear[0]),
        g: channel(linear[1]),
        b: channel(linear[2]),
    }
}

/// Rate of change of each cube-root LMS component along a chroma direction (a, b).
fn lms_slopes(a: f64, b: f64) -> Vector {
    [
        LAB_TO_LMS[0][1] * a + LAB_TO_LMS[0][2] * b,
        LAB_TO_LMS[1][1] * a + LAB_TO_LMS[1][2] * b,
        LAB_TO_LMS[2][1] * a + LAB_TO_LMS[2][2] * b,
    ]
}

/// Dot product of a channel row with per-channel values.
fn dot(row: Vector, values: Vector) -> f64 {
    row[0] * values[0] + row[1] * values[1] + row[2] * values[2]
}

/// Largest saturation (C/L) inside sRGB for hue (a, b): polynomial fit plus one Halley step.
fn max_saturation(a: f64, b: f64) -> f64 {
    // The original's `findIndex` test; channel 2 is the fallback because every hue clips somewhere.
    let channel = SATURATION_FIT
        .iter()
        .position(|([x, y], _)| x * a + y * b > 1.0)
        .unwrap_or(2);
    let [k0, k1, k2, k3, k4] = SATURATION_FIT[channel].1;
    let weights = LMS_TO_LINEAR_SRGB[channel];
    let saturation = k0 + k1 * a + k2 * b + k3 * a * a + k4 * a * b;

    let slopes = lms_slopes(a, b);
    let base = [
        1.0 + saturation * slopes[0],
        1.0 + saturation * slopes[1],
        1.0 + saturation * slopes[2],
    ];
    let f = dot(
        weights,
        [
            base[0] * base[0] * base[0],
            base[1] * base[1] * base[1],
            base[2] * base[2] * base[2],
        ],
    );
    let f1 = dot(
        weights,
        [
            3.0 * slopes[0] * base[0] * base[0],
            3.0 * slopes[1] * base[1] * base[1],
            3.0 * slopes[2] * base[2] * base[2],
        ],
    );
    let f2 = dot(
        weights,
        [
            6.0 * slopes[0] * slopes[0] * base[0],
            6.0 * slopes[1] * slopes[1] * base[1],
            6.0 * slopes[2] * slopes[2] * base[2],
        ],
    );
    saturation - (f * f1) / (f1 * f1 - 0.5 * f * f2)
}

/// Oklab lightness and chroma of the most saturated sRGB colour of hue (a, b).
fn cusp(a: f64, b: f64) -> [f64; 2] {
    let saturation = max_saturation(a, b);
    let linear = oklab_to_linear_srgb([1.0, saturation * a, saturation * b]);
    // The spread `Math.max(...)` propagates NaN, so a fully out-of-gamut hue yields NaN here as
    // well rather than silently picking a channel.
    let largest = js_max(js_max(linear[0], linear[1]), linear[2]);
    let lightness = (1.0 / largest).cbrt();
    [lightness, lightness * saturation]
}

/// Chroma where the constant-lightness line at `lightness` leaves the sRGB gamut.
fn max_chroma(a: f64, b: f64, lightness: f64, [cusp_l, cusp_c]: [f64; 2]) -> f64 {
    if lightness <= cusp_l {
        return (cusp_c * lightness) / cusp_l;
    }
    // Upper half: triangle edge, then one Halley step against each channel reaching 1.
    let t = (cusp_c * (lightness - 1.0)) / (cusp_l - 1.0);
    let slopes = lms_slopes(a, b);
    let lms = [
        lightness + t * slopes[0],
        lightness + t * slopes[1],
        lightness + t * slopes[2],
    ];
    let cubes = [
        lms[0] * lms[0] * lms[0],
        lms[1] * lms[1] * lms[1],
        lms[2] * lms[2] * lms[2],
    ];
    let first = [
        3.0 * slopes[0] * lms[0] * lms[0],
        3.0 * slopes[1] * lms[1] * lms[1],
        3.0 * slopes[2] * lms[2] * lms[2],
    ];
    let second = [
        6.0 * slopes[0] * slopes[0] * lms[0],
        6.0 * slopes[1] * slopes[1] * lms[1],
        6.0 * slopes[2] * slopes[2] * lms[2],
    ];
    let mut smallest = f64::MAX;
    for row in LMS_TO_LINEAR_SRGB {
        let f = dot(row, cubes) - 1.0;
        let f1 = dot(row, first);
        let f2 = dot(row, second);
        let u = f1 / (f1 * f1 - 0.5 * f * f2);
        let step = if u >= 0.0 { -f * u } else { f64::MAX };
        smallest = js_min(smallest, step);
    }
    t + smallest
}

/// OKHSL's chroma reference points at lightness `lightness` and hue (a, b): `[c0, c_mid, c_max]`.
fn chroma_stops(lightness: f64, a: f64, b: f64) -> [f64; 3] {
    let peak = cusp(a, b);
    let c_max = max_chroma(a, b, lightness, peak);
    // `min` propagates NaN like the original, so a NaN peak keeps the scale NaN.
    let k = c_max
        / js_min(
            lightness * (peak[1] / peak[0]),
            (1.0 - lightness) * (peak[1] / (1.0 - peak[0])),
        );
    let mid_s = 0.11516993
        + 1.0
            / (7.4477897
                + 4.1590124 * b
                + a * (-2.19557347
                    + 1.75198401 * b
                    + a * (-2.13704948 - 10.02301043 * b
                        + a * (-4.24894561 + 5.38770819 * b + 4.69891013 * a))));
    let mid_t = 0.11239642
        + 1.0
            / (1.6132032 - 0.68124379 * b
                + a * (0.40370612
                    + 0.90148123 * b
                    + a * (-0.27087943
                        + 0.6122399 * b
                        + a * (0.00299215 - 0.45399568 * b - 0.14661872 * a))));
    let c_mid = 0.9
        * k
        * (1.0 / (1.0 / pow4(lightness * mid_s) + 1.0 / pow4((1.0 - lightness) * mid_t)))
            .sqrt()
            .sqrt();
    let c0 = (1.0
        / (1.0 / ((lightness * 0.4) * (lightness * 0.4))
            + 1.0 / (((1.0 - lightness) * 0.8) * ((1.0 - lightness) * 0.8))))
        .sqrt();
    [c0, c_mid, c_max]
}

/// `x ** 4`, written as two squares so the compiler cannot widen the result of `powf`.
fn pow4(x: f64) -> f64 {
    let square = x * x;
    square * square
}

/// Convert OKHSL to sRGB channels, clipping out-of-gamut channels.
///
/// `hue` is in degrees, `saturation` and `lightness` are 0-1.
pub fn okhsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> RgbColor {
    let lab_lightness = okhsl_to_oklab_lightness(lightness);
    let mut lab: Vector = [lab_lightness, 0.0, 0.0];
    if lab_lightness > 0.0 && lab_lightness < 1.0 && saturation > 0.0 {
        let angle = (2.0 * std::f64::consts::PI * (((hue % 360.0) + 360.0) % 360.0)) / 360.0;
        let a = angle.cos();
        let b = angle.sin();
        let [c0, c_mid, c_max] = chroma_stops(lab_lightness, a, b);
        // Chroma rises from 0 through c_mid at s = 0.8 to c_max at s = 1.
        let chroma = if saturation < 0.8 {
            let t = 1.25 * saturation;
            let k1 = 0.8 * c0;
            (t * k1) / (1.0 - (1.0 - k1 / c_mid) * t)
        } else {
            let t = 5.0 * (saturation - 0.8);
            let k1 = (0.2 * c_mid * c_mid * 1.25 * 1.25) / c0;
            c_mid + (t * k1) / (1.0 - (1.0 - k1 / (c_max - c_mid)) * t)
        };
        lab = [lab_lightness, chroma * a, chroma * b];
    }
    linear_srgb_to_rgb(oklab_to_linear_srgb(lab))
}

/// Convert sRGB channels to OKHSL: hue in degrees (0 for grays), saturation and lightness 0-1.
pub fn rgb_to_okhsl(rgb: RgbColor) -> [f64; 3] {
    let [lab_lightness, lab_a, lab_b] = rgb_to_oklab(rgb);
    let chroma = js_hypot(lab_a, lab_b);
    let lightness = oklab_to_okhsl_lightness(lab_lightness);
    if chroma < 1e-9 || lightness <= 0.0 || lightness >= 1.0 {
        return [0.0, 0.0, lightness];
    }

    let hue = ((lab_b.atan2(lab_a) * 180.0) / std::f64::consts::PI + 360.0) % 360.0;
    let [c0, c_mid, c_max] = chroma_stops(lab_lightness, lab_a / chroma, lab_b / chroma);
    let saturation = if chroma < c_mid {
        let k1 = 0.8 * c0;
        0.8 * (chroma / (k1 + (1.0 - k1 / c_mid) * chroma))
    } else {
        let k1 = (0.2 * c_mid * c_mid * 1.25 * 1.25) / c0;
        let offset = chroma - c_mid;
        0.8 + 0.2 * (offset / (k1 + (1.0 - k1 / (c_max - c_mid)) * offset))
    };
    [hue, js_min(1.0, js_max(0.0, saturation)), lightness]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_functions_round_trip_the_endpoints() {
        assert_eq!(linear_srgb_to_rgb([0.0, 0.0, 0.0]).r, 0.0);
        assert_eq!(linear_srgb_to_rgb([1.0, 1.0, 1.0]).g, 255.0);
    }

    #[test]
    fn out_of_gamut_channels_clip() {
        let clipped = linear_srgb_to_rgb([-1.0, 2.0, 0.5]);
        assert_eq!((clipped.r, clipped.g), (0.0, 255.0));
    }

    #[test]
    fn achromatic_rgb_has_no_hue() {
        let black = RgbColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
        };
        assert_eq!(rgb_to_okhsl(black), [0.0, 0.0, 0.0]);
    }
}
