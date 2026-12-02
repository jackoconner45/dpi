// Fullscreen 3D braille dissolve/puzzle easter egg animation, ported from
// `modes/interactive/components/easter-egg-3d.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use dpi_tui::colors::{
    Color, TerminalColorMode, background_ansi, color_to_rgb, foreground_ansi, indexed_color,
    rgb_color,
};
use dpi_tui::component::{Component, MouseEvent, MouseEventType, MouseResult};
use dpi_tui::keybindings::get_keybindings;
use dpi_tui::width::visible_width;

use crate::modes::interactive::components::armin::{ARMIN_HEIGHT, ARMIN_WIDTH, is_armin_pixel};
use crate::modes::interactive::components::keybinding_hints::{
    KeyTextFormatOptions, format_key_text,
};
use crate::modes::interactive::theme::theme::{current_theme, is_light_theme, terminal_colors};

/// `(r, g, b)` channel triplet (`0.0..=255.0`).
pub type Rgb = [f64; 3];

/// Grid position `(col, row, layer)` in 3D block space.
pub type Cell3 = [isize; 3];

/// Selects which 3D easter egg bitmap to animate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EasterEgg3dKind {
    DpiLogo { column: usize, row: usize },
    Armin,
}

#[derive(Clone)]
struct ScreenCell {
    text: String,
    width: usize,
    fg: Rgb,
    bg: Option<Rgb>,
    delay: f64,
    ink: usize,
    seed: usize,
}

#[derive(Clone)]
struct Star {
    glyph: &'static str,
    tint: Rgb,
    strength: f64,
    phase: f64,
    speed: f64,
}

#[derive(Clone, Copy)]
struct Box3d {
    min: [f64; 3],
    max: [f64; 3],
    color: Rgb,
}

#[derive(Clone, Copy)]
struct Pose {
    center_x: f64,
    center_y: f64,
    scale: f64,
    yaw: f64,
    pitch: f64,
    roll: f64,
}

#[derive(Clone, Copy)]
struct BlockSpec {
    home: Cell3,
    color: Rgb,
}

/// 3D voxel model constructed from a 2D pixel grid.
#[derive(Clone)]
pub struct Model3d {
    columns: usize,
    rows: usize,
    blocks: Vec<BlockSpec>,
    camera_distance: f64,
    radius: f64,
    width_share: f64,
    origin: Option<(usize, usize)>,
    is_armin: bool,
}

const DEPTH: f64 = 0.7;
const FLY_START: f64 = 0.1;
const FLY_DURATION: f64 = 1.3;
const START_SCALE: f64 = 0.1;

const PUZZLE_START: f64 = FLY_START + FLY_DURATION + 3.0;
const PUZZLE_STEP: f64 = 0.3;
const PUZZLE_STEPS: usize = 12;
const PUZZLE_RETURN: f64 = 1.0;
const PUZZLE_HOLD: f64 = 0.6;
const PUZZLE_CYCLE: f64 = PUZZLE_STEP * PUZZLE_STEPS as f64 + PUZZLE_RETURN + PUZZLE_HOLD;

const PUZZLE_MOVES: [Cell3; 10] = [
    [1, 0, 0],
    [-1, 0, 0],
    [0, 1, 0],
    [0, -1, 0],
    [1, 0, 0],
    [-1, 0, 0],
    [0, 1, 0],
    [0, -1, 0],
    [0, 0, 1],
    [0, 0, -1],
];

const DUST_DURATION: f64 = 0.35;
const WAVE_SPREAD: f64 = 0.55;
const WAVE_JITTER: f64 = 0.12;
const DISSOLVE_END: f64 = FLY_START + WAVE_SPREAD + WAVE_JITTER + DUST_DURATION;
const BACKGROUND_FADE: f64 = 0.5;
const EXIT_DURATION: f64 = 1.1;
const STARS_START: f64 = 2.5;
const STARS_FADE: f64 = 2.0;
const STAR_DENSITY: f64 = 0.018;
const STAR_TINTS: [Rgb; 4] = [
    [255.0, 255.0, 255.0],
    [170.0, 195.0, 255.0],
    [255.0, 225.0, 170.0],
    [255.0, 190.0, 205.0],
];
const LOGO_COLOR_STEP: f64 = 5.0;
const LIGHT_HALO_STRENGTH: f64 = 0.3;
const HALO_RADIUS_X: usize = 6;
const HALO_RADIUS_Y: usize = 3;
const HALO_LEVELS: f64 = 32.0;
const STAR_ALPHA_LEVELS: f64 = 8.0;
const STAR_FLICKER_LEVELS: f64 = 3.0;
const HINT_FADE: f64 = 0.5;
const SPIN_RAMP: f64 = 1.4;
const SPIN_SPEED: f64 = std::f64::consts::TAU / PUZZLE_CYCLE;
const SPIN_LINGER: f64 = 0.6;
const FIRST_FRONT_VIEW: f64 =
    PUZZLE_START + PUZZLE_STEP * PUZZLE_STEPS as f64 + PUZZLE_RETURN + PUZZLE_HOLD / 2.0;

const DOT_BITS: [u8; 8] = [0x01, 0x08, 0x02, 0x10, 0x04, 0x20, 0x40, 0x80];
const CORAL: Rgb = [228.0, 138.0, 122.0];
const BLUE: Rgb = [79.0, 142.0, 179.0];
const YELLOW: Rgb = [234.0, 182.0, 93.0];

fn braille_char_safe(bits: u8) -> char {
    char::from_u32(0x2800 + u32::from(bits)).unwrap_or('⠀')
}

fn normalize_vec(v: [f64; 3]) -> [f64; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len == 0.0 {
        v
    } else {
        [v[0] / len, v[1] / len, v[2] / len]
    }
}

fn clamp01(value: f64) -> f64 {
    value.clamp(0.0, 1.0)
}

fn smooth(value: f64) -> f64 {
    let t = clamp01(value);
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

fn ease_out(value: f64) -> f64 {
    let t = 1.0 - clamp01(value);
    1.0 - t * t * t
}

fn mix_rgb(a: Rgb, b: Rgb, amount: f64) -> Rgb {
    [
        a[0] + (b[0] - a[0]) * amount,
        a[1] + (b[1] - a[1]) * amount,
        a[2] + (b[2] - a[2]) * amount,
    ]
}

fn hash(value: usize) -> f64 {
    let mut x = (value as u32 ^ 0x9e37_79b9).wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    x = x.wrapping_mul(0xc2b2_ae35);
    x ^= x >> 16;
    f64::from(x) / 4_294_967_296.0
}

fn is_light_rgb([r, g, b]: Rgb) -> bool {
    0.2126 * r + 0.7152 * g + 0.0722 * b > 128.0
}

fn to_rgb(color: Color) -> Rgb {
    let rgb = color_to_rgb(color);
    [rgb.r, rgb.g, rgb.b]
}

fn glyph_ink(text: &str, seed: f64) -> usize {
    if text.trim().is_empty() {
        return 0;
    }
    if text.len() == 1 && ".,:;'`-_·".contains(text) {
        return 2;
    }
    if text.chars().all(|c| ('\u{2500}'..='\u{257f}').contains(&c)) {
        return 3;
    }
    4 + (seed * 3.0).floor() as usize
}

/// Builds the 4x4 dpi-logo [`Model3d`] lifting off at `(column, row)`.
#[must_use]
pub fn dpi_logo_model(column: usize, row: usize) -> Model3d {
    let pixels = ["ccc.", "b.c.", "bb.y", "b..y"];
    let mut blocks = Vec::new();
    for (r, row_str) in pixels.iter().enumerate() {
        for (c, ch) in row_str.chars().enumerate() {
            let color = match ch {
                'c' => Some(CORAL),
                'b' => Some(BLUE),
                'y' => Some(YELLOW),
                _ => None,
            };
            if let Some(color) = color {
                blocks.push(BlockSpec {
                    home: [c as isize, r as isize, 0],
                    color,
                });
            }
        }
    }
    let cols = 4.0f64;
    let rows = 4.0f64;
    Model3d {
        columns: 4,
        rows: 4,
        blocks,
        camera_distance: 10.0,
        radius: ((cols / 2.0).powi(2) + (rows / 2.0).powi(2) + (1.0 + DEPTH / 2.0).powi(2)).sqrt(),
        width_share: 0.35,
        origin: Some((column, row)),
        is_armin: false,
    }
}

/// Builds the 31x36 Armin [`Model3d`] colored by `accent`.
#[must_use]
pub fn armin_model(color: Rgb) -> Model3d {
    let mut blocks = Vec::new();
    for r in 0..ARMIN_HEIGHT {
        for c in 0..ARMIN_WIDTH {
            if is_armin_pixel(c, r) {
                blocks.push(BlockSpec {
                    home: [c as isize, r as isize, 0],
                    color,
                });
            }
        }
    }
    let cols = ARMIN_WIDTH as f64;
    let rows = ARMIN_HEIGHT as f64;
    Model3d {
        columns: ARMIN_WIDTH,
        rows: ARMIN_HEIGHT,
        blocks,
        camera_distance: 80.0,
        radius: ((cols / 2.0).powi(2) + (rows / 2.0).powi(2) + (1.0 + DEPTH / 2.0).powi(2)).sqrt(),
        width_share: 0.45,
        origin: None,
        is_armin: true,
    }
}

fn model_puzzle_moves(model: &Model3d, random: f64) -> usize {
    if model.is_armin {
        (model.blocks.len() as f64 * (0.03 + random * 0.04)).round() as usize
    } else if random < 0.4 {
        2
    } else {
        1
    }
}

fn shuffle_steps(model: &Model3d, cycle: usize) -> Vec<Vec<Cell3>> {
    let cols = model.columns as isize;
    let rows = model.rows as isize;
    let mut positions: Vec<Cell3> = model.blocks.iter().map(|b| b.home).collect();
    let mut steps = vec![positions.clone()];
    let mut last_moved = HashSet::new();
    let mut rand_seed = cycle.wrapping_mul(7_919).wrapping_add(1);
    let mut next_rand = || {
        let v = hash(rand_seed);
        rand_seed = rand_seed.wrapping_add(1);
        v
    };
    let cell_key = |p: Cell3| ((p[2] + 1) * rows + p[1]) * cols + p[0];

    for _ in 0..PUZZLE_STEPS {
        let mut occupied: HashSet<isize> = positions.iter().copied().map(cell_key).collect();
        let mut next_positions = positions.clone();
        let mut moved = HashSet::new();
        let move_count = model_puzzle_moves(model, next_rand());
        for _ in 0..move_count {
            let mut candidates = Vec::new();
            for (block_idx, pos) in positions.iter().enumerate() {
                if moved.contains(&block_idx) {
                    continue;
                }
                for [dx, dy, dz] in PUZZLE_MOVES {
                    let target = [pos[0] + dx, pos[1] + dy, pos[2] + dz];
                    if target[0] < 0
                        || target[0] >= cols
                        || target[1] < 0
                        || target[1] >= rows
                        || target[2] < -1
                        || target[2] > 1
                        || occupied.contains(&cell_key(target))
                    {
                        continue;
                    }
                    candidates.push((block_idx, target));
                }
            }
            let fresh: Vec<(usize, Cell3)> = candidates
                .iter()
                .copied()
                .filter(|(b, _)| !last_moved.contains(b))
                .collect();
            let pool = if fresh.is_empty() {
                &candidates
            } else {
                &fresh
            };
            if pool.is_empty() {
                break;
            }
            let idx = (next_rand() * pool.len() as f64).floor() as usize;
            let (block, target) = pool[idx.min(pool.len() - 1)];
            occupied.insert(cell_key(target));
            next_positions[block] = target;
            moved.insert(block);
        }
        last_moved = moved;
        positions = next_positions;
        steps.push(positions.clone());
    }
    steps
}

fn rotation_matrix(yaw: f64, pitch: f64, roll: f64) -> [f64; 9] {
    let (sy, cy) = yaw.sin_cos();
    let (sx, cx) = pitch.sin_cos();
    let (sz, cz) = roll.sin_cos();
    let ry = [cy, 0.0, sy, 0.0, 1.0, 0.0, -sy, 0.0, cy];
    let rx = [1.0, 0.0, 0.0, 0.0, cx, -sx, 0.0, sx, cx];
    let rz = [cz, -sz, 0.0, sz, cz, 0.0, 0.0, 0.0, 1.0];
    let mul = |a: [f64; 9], b: [f64; 9]| -> [f64; 9] {
        let mut r = [0.0; 9];
        for row in 0..3 {
            for col in 0..3 {
                r[row * 3 + col] =
                    a[row * 3] * b[col] + a[row * 3 + 1] * b[3 + col] + a[row * 3 + 2] * b[6 + col];
            }
        }
        r
    };
    mul(rz, mul(rx, ry))
}

fn base_spin_phase(time: f64) -> f64 {
    let elapsed = time - FLY_START;
    if elapsed <= 0.0 {
        return 0.0;
    }
    let u = elapsed / SPIN_RAMP;
    if u < 1.0 {
        SPIN_SPEED * SPIN_RAMP * (u.powi(6) - 3.0 * u.powi(5) + 2.5 * u.powi(4))
    } else {
        SPIN_SPEED * (SPIN_RAMP * 0.5 + elapsed - SPIN_RAMP)
    }
}

fn spin_alignment() -> f64 {
    std::f64::consts::TAU - (base_spin_phase(FIRST_FRONT_VIEW) % std::f64::consts::TAU)
}

fn spin_phase(time: f64) -> f64 {
    base_spin_phase(time) + spin_alignment() * smooth((time - FLY_START) / FLY_DURATION)
}

fn spin_angle(time: f64) -> f64 {
    let phase = spin_phase(time);
    phase - SPIN_LINGER * phase.sin()
}

struct Face {
    axis: usize,
    plane: f64,
    u_min: f64,
    u_max: f64,
    v_min: f64,
    v_max: f64,
    min_x: usize,
    min_y: usize,
    max_x: usize,
    max_y: usize,
    red: f64,
    green: f64,
    blue: f64,
}

struct BlockRaster {
    bits: Vec<u8>,
    counts: Vec<u8>,
    rgb: Vec<f64>,
    halo_amount: Vec<f64>,
    halo_rgb: Vec<f64>,
    width: usize,
    height: usize,
    depth: Vec<f64>,
    face_ids: Vec<u16>,
    dirty: Option<(usize, usize, usize, usize)>,
    halo_dirty: Option<(usize, usize, usize, usize)>,
    camera_distance: f64,
}

impl BlockRaster {
    fn new(camera_distance: f64) -> Self {
        Self {
            bits: Vec::new(),
            counts: Vec::new(),
            rgb: Vec::new(),
            halo_amount: Vec::new(),
            halo_rgb: Vec::new(),
            width: 0,
            height: 0,
            depth: Vec::new(),
            face_ids: Vec::new(),
            dirty: None,
            halo_dirty: None,
            camera_distance,
        }
    }

    fn render(
        &mut self,
        width: usize,
        height: usize,
        pose: Pose,
        boxes: &[Box3d],
        background: Rgb,
        halo_strength: f64,
    ) {
        let dot_w = width * 2;
        let dot_h = height * 4;
        if width != self.width || height != self.height {
            self.width = width;
            self.height = height;
            self.bits = vec![0; width * height];
            self.counts = vec![0; width * height];
            self.rgb = vec![0.0; width * height * 3];
            self.halo_amount = vec![0.0; width * height];
            self.halo_rgb = vec![0.0; width * height * 3];
            self.halo_dirty = None;
            self.depth = vec![f64::INFINITY; dot_w * dot_h];
            self.face_ids = vec![0; dot_w * dot_h];
            self.dirty = None;
        } else {
            if let Some((min_x, min_y, max_x, max_y)) = self.dirty.take() {
                for row in min_y..=max_y {
                    let s = row * width + min_x;
                    let e = row * width + max_x + 1;
                    self.bits[s..e].fill(0);
                    self.counts[s..e].fill(0);
                    self.rgb[s * 3..e * 3].fill(0.0);
                }
            }
            if let Some((min_x, min_y, max_x, max_y)) = self.halo_dirty.take() {
                for row in min_y..=max_y {
                    let s = row * width + min_x;
                    let e = row * width + max_x + 1;
                    self.halo_amount[s..e].fill(0.0);
                    self.halo_rgb[s * 3..e * 3].fill(0.0);
                }
            }
        }

        let m = rotation_matrix(pose.yaw, pose.pitch, pose.roll);
        let origin = [
            m[6] * self.camera_distance,
            m[7] * self.camera_distance,
            m[8] * self.camera_distance,
        ];
        let light = is_light_rgb(background);
        let faces = self.visible_faces(&m, origin, pose, boxes, dot_w, dot_h, light);
        if faces.is_empty() {
            return;
        }

        let mut min_x = dot_w;
        let mut min_y = dot_h;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        for f in &faces {
            min_x = min_x.min(f.min_x);
            min_y = min_y.min(f.min_y);
            max_x = max_x.max(f.max_x);
            max_y = max_y.max(f.max_y);
        }
        if max_x < min_x || max_y < min_y {
            return;
        }

        for (face_idx, face) in faces.iter().enumerate() {
            let a = face.axis;
            let u = (a + 1) % 3;
            let v = (a + 2) % 3;
            let origin_a = origin[a];
            let origin_u = origin[u];
            let origin_v = origin[v];
            let step_a = m[a] / pose.scale;
            let step_u = m[u] / pose.scale;
            let step_v = m[v] / pose.scale;
            let sx = (face.min_x as f64 + 0.5 - pose.center_x) / pose.scale;
            for dot_y in face.min_y..=face.max_y {
                let sy = (dot_y as f64 + 0.5 - pose.center_y) / pose.scale;
                let mut dir_a = m[a] * sx + m[3 + a] * sy - m[6 + a] * self.camera_distance;
                let mut dir_u = m[u] * sx + m[3 + u] * sy - m[6 + u] * self.camera_distance;
                let mut dir_v = m[v] * sx + m[3 + v] * sy - m[6 + v] * self.camera_distance;
                for (index, _dot_x) in (dot_y * dot_w + face.min_x..).zip(face.min_x..=face.max_x) {
                    let t = (face.plane - origin_a) / dir_a;
                    if t > 0.0 && t < self.depth[index] {
                        let hit_u = origin_u + t * dir_u;
                        let hit_v = origin_v + t * dir_v;
                        if hit_u >= face.u_min
                            && hit_u <= face.u_max
                            && hit_v >= face.v_min
                            && hit_v <= face.v_max
                        {
                            self.depth[index] = t;
                            self.face_ids[index] = (face_idx + 1) as u16;
                        }
                    }
                    dir_a += step_a;
                    dir_u += step_u;
                    dir_v += step_v;
                }
            }
        }

        let mut cell_min_x = width;
        let mut cell_min_y = height;
        let mut cell_max_x = 0usize;
        let mut cell_max_y = 0usize;
        let mut any_cell = false;

        for dot_y in min_y..=max_y {
            for (index, dot_x) in (dot_y * dot_w + min_x..).zip(min_x..=max_x) {
                let id = self.face_ids[index];
                if id != 0 {
                    let face = &faces[(id - 1) as usize];
                    let fog =
                        clamp01(0.15 - self.camera_distance * (1.0 - self.depth[index]) * 0.12)
                            * if light { 0.5 } else { 1.0 };
                    self.face_ids[index] = 0;
                    self.depth[index] = f64::INFINITY;
                    let cell_x = dot_x >> 1;
                    let cell_y = dot_y >> 2;
                    let cell = cell_y * width + cell_x;
                    self.bits[cell] |= DOT_BITS[(dot_y & 3) * 2 + (dot_x & 1)];
                    self.counts[cell] = self.counts[cell].saturating_add(1);
                    self.rgb[cell * 3] += face.red + (background[0] - face.red) * fog;
                    self.rgb[cell * 3 + 1] += face.green + (background[1] - face.green) * fog;
                    self.rgb[cell * 3 + 2] += face.blue + (background[2] - face.blue) * fog;
                    cell_min_x = cell_min_x.min(cell_x);
                    cell_min_y = cell_min_y.min(cell_y);
                    cell_max_x = cell_max_x.max(cell_x);
                    cell_max_y = cell_max_y.max(cell_y);
                    any_cell = true;
                }
            }
        }

        if any_cell {
            self.dirty = Some((cell_min_x, cell_min_y, cell_max_x, cell_max_y));
        }
        if halo_strength > 0.0 {
            self.render_halo(halo_strength);
        }
    }

    fn render_halo(&mut self, strength: f64) {
        let Some((c_min_x, c_min_y, c_max_x, c_max_y)) = self.dirty else {
            return;
        };
        let min_x = c_min_x.saturating_sub(HALO_RADIUS_X);
        let max_x = (self.width - 1).min(c_max_x + HALO_RADIUS_X);
        let min_y = c_min_y.saturating_sub(HALO_RADIUS_Y);
        let max_y = (self.height - 1).min(c_max_y + HALO_RADIUS_Y);
        let region_width = max_x - min_x + 1;

        let tent = |radius: usize| -> Vec<f64> {
            let weights: Vec<f64> = (0..=(radius * 2))
                .map(|i| (radius + 1 - i.abs_diff(radius)) as f64)
                .collect();
            let total: f64 = weights.iter().sum();
            weights.into_iter().map(|w| w / total).collect()
        };
        let weights_x = tent(HALO_RADIUS_X);
        let weights_y = tent(HALO_RADIUS_Y);

        let rows = c_max_y - c_min_y + 1;
        let mut horizontal = vec![0.0; rows * region_width * 4];
        for y in c_min_y..=c_max_y {
            for x in min_x..=max_x {
                let mut coverage = 0.0;
                let mut red = 0.0;
                let mut green = 0.0;
                let mut blue = 0.0;
                for dx in -(HALO_RADIUS_X as isize)..=(HALO_RADIUS_X as isize) {
                    let sx = x as isize + dx;
                    if sx < c_min_x as isize || sx > c_max_x as isize {
                        continue;
                    }
                    let source = y * self.width + sx as usize;
                    let count = self.counts[source] as f64;
                    if count == 0.0 {
                        continue;
                    }
                    let w = weights_x[(dx + HALO_RADIUS_X as isize) as usize] / 8.0;
                    coverage += count * w;
                    red += self.rgb[source * 3] * w;
                    green += self.rgb[source * 3 + 1] * w;
                    blue += self.rgb[source * 3 + 2] * w;
                }
                let target = ((y - c_min_y) * region_width + (x - min_x)) * 4;
                horizontal[target] = coverage;
                horizontal[target + 1] = red;
                horizontal[target + 2] = green;
                horizontal[target + 3] = blue;
            }
        }

        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let mut coverage = 0.0;
                let mut red = 0.0;
                let mut green = 0.0;
                let mut blue = 0.0;
                for dy in -(HALO_RADIUS_Y as isize)..=(HALO_RADIUS_Y as isize) {
                    let sy = y as isize + dy;
                    if sy < c_min_y as isize || sy > c_max_y as isize {
                        continue;
                    }
                    let w = weights_y[(dy + HALO_RADIUS_Y as isize) as usize];
                    let source = ((sy as usize - c_min_y) * region_width + (x - min_x)) * 4;
                    coverage += horizontal[source] * w;
                    red += horizontal[source + 1] * w;
                    green += horizontal[source + 2] * w;
                    blue += horizontal[source + 3] * w;
                }
                let target = y * self.width + x;
                let count = self.counts[target] as f64;
                if count > 0.0 && count / 8.0 > coverage {
                    coverage = count / 8.0;
                    red = (self.rgb[target * 3] / count) * coverage;
                    green = (self.rgb[target * 3 + 1] / count) * coverage;
                    blue = (self.rgb[target * 3 + 2] / count) * coverage;
                }
                if coverage <= 0.0 {
                    continue;
                }
                let amount =
                    (strength * coverage.min(1.0).powf(0.7) * HALO_LEVELS).round() / HALO_LEVELS;
                if amount <= 0.0 {
                    continue;
                }
                self.halo_amount[target] = amount;
                self.halo_rgb[target * 3] =
                    (red / coverage / LOGO_COLOR_STEP).round() * LOGO_COLOR_STEP;
                self.halo_rgb[target * 3 + 1] =
                    (green / coverage / LOGO_COLOR_STEP).round() * LOGO_COLOR_STEP;
                self.halo_rgb[target * 3 + 2] =
                    (blue / coverage / LOGO_COLOR_STEP).round() * LOGO_COLOR_STEP;
            }
        }
        self.halo_dirty = Some((min_x, min_y, max_x, max_y));
    }

    #[allow(clippy::too_many_arguments)]
    fn visible_faces(
        &self,
        m: &[f64; 9],
        origin: [f64; 3],
        pose: Pose,
        boxes: &[Box3d],
        dot_w: usize,
        dot_h: usize,
        light_background: bool,
    ) -> Vec<Face> {
        let light_dir = normalize_vec([-0.45, -0.6, 0.75]);
        let half_vec = normalize_vec([light_dir[0], light_dir[1], light_dir[2] + 1.0]);
        let mut faces = Vec::new();
        for (bi, b) in boxes.iter().enumerate() {
            for a in 0..3 {
                let u = (a + 1) % 3;
                let v = (a + 2) % 3;
                for side in [-1.0f64, 1.0f64] {
                    let plane = if side > 0.0 { b.max[a] } else { b.min[a] };
                    if (origin[a] - plane) * side <= 0.0 {
                        continue;
                    }
                    let covered = boxes.iter().enumerate().any(|(oi, other)| {
                        oi != bi
                            && (if side > 0.0 {
                                other.min[a]
                            } else {
                                other.max[a]
                            }) == plane
                            && other.min[u] <= b.min[u]
                            && other.max[u] >= b.max[u]
                            && other.min[v] <= b.min[v]
                            && other.max[v] >= b.max[v]
                    });
                    if covered {
                        continue;
                    }

                    let mut min_x = f64::INFINITY;
                    let mut min_y = f64::INFINITY;
                    let mut max_x = f64::NEG_INFINITY;
                    let mut max_y = f64::NEG_INFINITY;
                    let mut corner = [0.0; 3];
                    for cu in [b.min[u], b.max[u]] {
                        for cv in [b.min[v], b.max[v]] {
                            corner[a] = plane;
                            corner[u] = cu;
                            corner[v] = cv;
                            let x = m[0] * corner[0] + m[1] * corner[1] + m[2] * corner[2];
                            let y = m[3] * corner[0] + m[4] * corner[1] + m[5] * corner[2];
                            let z = m[6] * corner[0] + m[7] * corner[1] + m[8] * corner[2];
                            let perspective =
                                (pose.scale * self.camera_distance) / (self.camera_distance - z);
                            let sx = pose.center_x + x * perspective;
                            let sy = pose.center_y + y * perspective;
                            min_x = min_x.min(sx);
                            min_y = min_y.min(sy);
                            max_x = max_x.max(sx);
                            max_y = max_y.max(sy);
                        }
                    }

                    if max_x < 0.0 || max_y < 0.0 {
                        continue;
                    }
                    let f_min_x = (min_x.floor().max(0.0)) as usize;
                    let f_min_y = (min_y.floor().max(0.0)) as usize;
                    let f_max_x = (dot_w.saturating_sub(1)).min(max_x.ceil().max(0.0) as usize);
                    let f_max_y = (dot_h.saturating_sub(1)).min(max_y.ceil().max(0.0) as usize);
                    if f_max_x < f_min_x || f_max_y < f_min_y {
                        continue;
                    }

                    let nx = m[a] * side;
                    let ny = m[3 + a] * side;
                    let nz = m[6 + a] * side;
                    let diffuse =
                        (nx * light_dir[0] + ny * light_dir[1] + nz * light_dir[2]).max(0.0);
                    let rim = (nx * 0.8 - nz * 0.3).max(0.0);
                    let specular = if light_background {
                        0.0
                    } else {
                        (nx * half_vec[0] + ny * half_vec[1] + nz * half_vec[2])
                            .max(0.0)
                            .powi(24)
                            * 0.6
                            * 255.0
                    };
                    let l = if light_background {
                        (0.55 + diffuse * 0.45 + rim * 0.1).min(1.0)
                    } else {
                        0.45 + diffuse * 0.78 + rim * 0.25
                    };
                    faces.push(Face {
                        axis: a,
                        plane,
                        u_min: b.min[u],
                        u_max: b.max[u],
                        v_min: b.min[v],
                        v_max: b.max[v],
                        min_x: f_min_x,
                        min_y: f_min_y,
                        max_x: f_max_x,
                        max_y: f_max_y,
                        red: (b.color[0] * l + specular).min(255.0),
                        green: (b.color[1] * l + specular).min(255.0),
                        blue: (b.color[2] * l + specular).min(255.0),
                    });
                }
            }
        }
        faces
    }
}

fn parse_screen(
    lines: &[String],
    width: usize,
    foreground: Rgb,
    background: Rgb,
) -> Vec<Vec<ScreenCell>> {
    let palette = |index: f64| -> Rgb { indexed_color(index).map(to_rgb).unwrap_or(foreground) };
    lines
        .iter()
        .map(|line| {
            let mut cells: Vec<ScreenCell> = Vec::new();
            let mut fg: Option<Rgb> = None;
            let mut bg: Option<Rgb> = None;
            let mut dim = false;
            let mut inverse = false;

            let apply_sgr = |params: &str,
                             fg: &mut Option<Rgb>,
                             bg: &mut Option<Rgb>,
                             dim: &mut bool,
                             inverse: &mut bool| {
                let codes: Vec<&str> = if params.is_empty() {
                    vec!["0"]
                } else {
                    params.split(';').collect()
                };
                let mut i = 0usize;
                while i < codes.len() {
                    let parts: Vec<Option<i32>> =
                        codes[i].split(':').map(|p| p.parse::<i32>().ok()).collect();
                    let code = parts[0].unwrap_or(0);
                    if code == 38 || code == 48 {
                        let args: Vec<i32> = if parts.len() > 1 {
                            parts[1..].iter().flatten().copied().collect()
                        } else {
                            let kind = codes
                                .get(i + 1)
                                .and_then(|s| s.parse::<i32>().ok())
                                .unwrap_or(0);
                            let count = if kind == 5 {
                                2
                            } else if kind == 2 {
                                4
                            } else {
                                1
                            };
                            let collected: Vec<i32> = codes
                                [i + 1..(i + 1 + count).min(codes.len())]
                                .iter()
                                .filter_map(|s| s.parse::<i32>().ok())
                                .collect();
                            i += count;
                            collected
                        };
                        let color = if args.first() == Some(&5) && args.len() > 1 {
                            Some(palette(f64::from(args[1])))
                        } else if args.first() == Some(&2) && args.len() >= 4 {
                            Some([f64::from(args[1]), f64::from(args[2]), f64::from(args[3])])
                        } else {
                            None
                        };
                        if let Some(c) = color {
                            if code == 38 {
                                *fg = Some(c);
                            } else {
                                *bg = Some(c);
                            }
                        }
                    } else if code == 0 {
                        *fg = None;
                        *bg = None;
                        *dim = false;
                        *inverse = false;
                    } else if code == 2 {
                        *dim = true;
                    } else if code == 22 {
                        *dim = false;
                    } else if code == 7 {
                        *inverse = true;
                    } else if code == 27 {
                        *inverse = false;
                    } else if (30..=37).contains(&code) {
                        *fg = Some(palette(f64::from(code - 30)));
                    } else if (90..=97).contains(&code) {
                        *fg = Some(palette(f64::from(code - 90 + 8)));
                    } else if code == 39 {
                        *fg = None;
                    } else if (40..=47).contains(&code) {
                        *bg = Some(palette(f64::from(code - 40)));
                    } else if (100..=107).contains(&code) {
                        *bg = Some(palette(f64::from(code - 100 + 8)));
                    } else if code == 49 {
                        *bg = None;
                    }
                    i += 1;
                }
            };

            let push_text = |text: &str,
                             cells: &mut Vec<ScreenCell>,
                             fg: Option<Rgb>,
                             bg: Option<Rgb>,
                             dim: bool,
                             inverse: bool| {
                for ch in text.chars() {
                    let s = ch.to_string();
                    let w = visible_width(&s);
                    if w == 0 || cells.len() + w > width {
                        continue;
                    }
                    let mut cell_fg = fg.unwrap_or(foreground);
                    let mut cell_bg = bg;
                    if inverse {
                        cell_fg = bg.unwrap_or(background);
                        cell_bg = Some(fg.unwrap_or(foreground));
                    }
                    if dim {
                        cell_fg = mix_rgb(cell_fg, cell_bg.unwrap_or(background), 0.4);
                    }
                    let cell = ScreenCell {
                        text: s,
                        width: w,
                        fg: cell_fg,
                        bg: cell_bg,
                        delay: 0.0,
                        ink: 0,
                        seed: 0,
                    };
                    if w == 2 {
                        let mut placeholder = cell.clone();
                        placeholder.text.clear();
                        placeholder.width = 0;
                        cells.push(cell);
                        cells.push(placeholder);
                    } else {
                        cells.push(cell);
                    }
                }
            };

            let bytes = line.as_bytes();
            let mut idx = 0usize;
            while idx < bytes.len() {
                if let Some(rel) = line[idx..].find('\x1b') {
                    let seq_start = idx + rel;
                    if seq_start > idx {
                        push_text(&line[idx..seq_start], &mut cells, fg, bg, dim, inverse);
                    }
                    let rest = &bytes[seq_start + 1..];
                    match rest.first().copied() {
                        Some(b'[') => {
                            let mut end = seq_start + 2;
                            while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                                end += 1;
                            }
                            if end < bytes.len() && bytes[end] == b'm' {
                                apply_sgr(
                                    &line[seq_start + 2..end],
                                    &mut fg,
                                    &mut bg,
                                    &mut dim,
                                    &mut inverse,
                                );
                            }
                            idx = (end + 1).min(bytes.len());
                        }
                        Some(b']' | b'_' | b'P' | b'^') => {
                            let search_from = (seq_start + 2).min(bytes.len());
                            let tail = &line[search_from..];
                            let bell = tail.find('\x07');
                            let st = tail.find("\x1b\\");
                            idx = match (bell, st) {
                                (None, None) => bytes.len(),
                                (Some(b), Some(s)) if b < s => search_from + b + 1,
                                (Some(b), None) => search_from + b + 1,
                                (_, Some(s)) => search_from + s + 2,
                            };
                        }
                        _ => idx = (seq_start + 2).min(bytes.len()),
                    }
                } else {
                    push_text(&line[idx..], &mut cells, fg, bg, dim, inverse);
                    break;
                }
            }
            cells
        })
        .collect()
}

struct ExitState {
    start: Instant,
    time: f64,
    yaw: f64,
    target_yaw: f64,
    offsets: Vec<[f64; 3]>,
}

/// Interactive fullscreen 3D braille dissolve/puzzle animation component.
pub struct EasterEgg3dAnimation {
    screen: Vec<String>,
    model: Model3d,
    foreground: Rgb,
    background: Rgb,
    terminal_rows: usize,
    on_done: Option<Box<dyn FnMut()>>,
    start_time: Instant,
    exit: Option<ExitState>,
    shuffle: Option<(usize, Vec<Vec<Cell3>>)>,
    screen_width: usize,
    screen_height: usize,
    stars: Vec<Option<Star>>,
    cells: Vec<Vec<ScreenCell>>,
    ansi_cache: RefCell<HashMap<isize, String>>,
    raster: RefCell<BlockRaster>,
    finished: bool,
}

impl EasterEgg3dAnimation {
    /// Creates a new animation overlay dissolving `screen` into `model`.
    #[must_use]
    pub fn new(
        screen: Vec<String>,
        model: Model3d,
        foreground: Option<Rgb>,
        background: Option<Rgb>,
        terminal_rows: usize,
        on_done: Box<dyn FnMut()>,
    ) -> Self {
        let colors = current_theme().colors(&terminal_colors());
        let fg = foreground
            .unwrap_or_else(|| to_rgb(colors.get("text").copied().unwrap_or(Color::Indexed(15))));
        let bg = background.unwrap_or_else(|| {
            if is_light_theme(None) {
                [255.0, 255.0, 255.0]
            } else {
                [0.0, 0.0, 0.0]
            }
        });
        let camera_distance = model.camera_distance;
        Self {
            screen,
            model,
            foreground: fg,
            background: bg,
            terminal_rows: terminal_rows.max(1),
            on_done: Some(on_done),
            start_time: Instant::now(),
            exit: None,
            shuffle: None,
            screen_width: 0,
            screen_height: 0,
            stars: Vec::new(),
            cells: Vec::new(),
            ansi_cache: RefCell::new(HashMap::new()),
            raster: RefCell::new(BlockRaster::new(camera_distance)),
            finished: false,
        }
    }

    /// Creates a ready-to-render 3D animation for `kind` using active theme colors.
    #[must_use]
    pub fn for_kind(
        kind: EasterEgg3dKind,
        screen: Vec<String>,
        terminal_rows: usize,
        on_done: Box<dyn FnMut()>,
    ) -> Self {
        let colors = current_theme().colors(&terminal_colors());
        let accent = to_rgb(colors.get("accent").copied().unwrap_or(Color::Indexed(6)));
        let model = match kind {
            EasterEgg3dKind::DpiLogo { column, row } => dpi_logo_model(column, row),
            EasterEgg3dKind::Armin => armin_model(accent),
        };
        Self::new(screen, model, None, None, terminal_rows, on_done)
    }

    /// Updates the terminal row count on resize.
    pub fn set_terminal_rows(&mut self, rows: usize) {
        self.terminal_rows = rows.max(1);
    }

    /// Begins smooth reverse exit animation; calling twice finishes immediately.
    pub fn close(&mut self) {
        if self.exit.is_some() {
            self.finish();
            return;
        }
        let time = self.elapsed();
        let yaw = spin_angle(time);
        let turn = std::f64::consts::TAU;
        let offsets = self.block_offsets(time);
        self.exit = Some(ExitState {
            start: Instant::now(),
            time,
            yaw,
            target_yaw: (yaw / turn).ceil() * turn,
            offsets,
        });
    }

    /// Advances animation state and returns `true` once the exit animation has completed.
    pub fn tick(&mut self) -> bool {
        if self.finished {
            return true;
        }
        if self.exit.is_some() && self.exit_progress() >= 1.0 {
            self.finish();
            return true;
        }
        false
    }

    /// Renders a frame at `elapsed_secs` (exposed for deterministic unit tests and frame stepping).
    #[must_use]
    pub fn render_at(&mut self, width: usize, elapsed_secs: f64) -> Vec<String> {
        let height = self.terminal_rows.max(1);
        if width != self.screen_width || height != self.screen_height {
            self.screen_width = width;
            self.screen_height = height;
            self.cells = self.prepare_cells(width);
            self.stars = prepare_stars(width, height);
        }

        let (dissolve_time, pose, hint_alpha, star_alpha, offsets) = if let Some(exit) = &self.exit
        {
            let progress = self.exit_progress();
            let landing = clamp01(progress / 0.8);
            let settle = 1.0 - smooth(landing);
            let mut p = self.pose(
                width,
                height,
                self.fly_progress(exit.time) * settle,
                exit.time,
            );
            p.yaw = exit.yaw + (exit.target_yaw - exit.yaw) * ease_out(landing);
            p.pitch *= settle;
            p.roll *= settle;
            let gather = 1.0 - smooth(progress / 0.5);
            let offsets: Vec<[f64; 3]> = exit
                .offsets
                .iter()
                .map(|[x, y, z]| [x * gather, y * gather, z * gather])
                .collect();
            (
                exit.time.min(DISSOLVE_END) * (1.0 - progress),
                p,
                self.hint_alpha(exit.time) * (1.0 - smooth(progress / 0.2)),
                self.star_alpha(exit.time) * (1.0 - smooth(progress / 0.3)),
                offsets,
            )
        } else {
            let t = elapsed_secs;
            (
                t,
                self.pose(width, height, self.fly_progress(t), t),
                self.hint_alpha(t),
                self.star_alpha(t),
                self.block_offsets(t),
            )
        };

        self.render_internal(
            width,
            height,
            dissolve_time,
            pose,
            hint_alpha,
            star_alpha,
            &offsets,
            elapsed_secs,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_internal(
        &self,
        width: usize,
        height: usize,
        dissolve_time: f64,
        pose: Pose,
        hint_alpha: f64,
        star_alpha: f64,
        offsets: &[[f64; 3]],
        now: f64,
    ) -> Vec<String> {
        let cols = self.model.columns as f64;
        let rows = self.model.rows as f64;
        let boxes: Vec<Box3d> = self
            .model
            .blocks
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let [dx, dy, dz] = offsets.get(i).copied().unwrap_or([0.0, 0.0, 0.0]);
                let x = b.home[0] as f64 - cols / 2.0 + dx;
                let y = b.home[1] as f64 - rows / 2.0 + dy;
                Box3d {
                    min: [x, y, dz - DEPTH / 2.0],
                    max: [x + 1.0, y + 1.0, dz + DEPTH / 2.0],
                    color: b.color,
                }
            })
            .collect();

        let halo_strength = if is_light_rgb(self.background) {
            LIGHT_HALO_STRENGTH
        } else {
            0.0
        };
        let mut raster = self.raster.borrow_mut();
        raster.render(width, height, pose, &boxes, self.background, halo_strength);

        let background_fade = smooth(dissolve_time / BACKGROUND_FADE);
        let text_fade = smooth(dissolve_time / 0.6) * 0.3;
        let text_active = dissolve_time < DISSOLVE_END || background_fade < 1.0;
        let hint = self.hint(width, height, hint_alpha);
        let frame = (dissolve_time * 14.0).floor() as usize;
        let star_level = (star_alpha * STAR_ALPHA_LEVELS).round() / STAR_ALPHA_LEVELS;

        let mut out = Vec::with_capacity(height);
        for row in 0..height {
            let cells = self.cells.get(row).map(Vec::as_slice).unwrap_or(&[]);
            let mut line = String::new();
            let mut current_fg: isize = -1;
            let mut current_bg: isize = -1;

            let emit = |line: &mut String,
                        current_fg: &mut isize,
                        current_bg: &mut isize,
                        text: &str,
                        fg: Option<Rgb>,
                        bg: Option<Rgb>| {
                let fg_key = fg.map(pack_rgb).unwrap_or(-1);
                let bg_key = bg.map(pack_rgb).unwrap_or(-1);
                if fg_key != *current_fg && text != " " {
                    if fg_key >= 0 {
                        line.push_str(&self.ansi_cached(fg_key, false));
                    } else {
                        line.push_str("\x1b[39m");
                    }
                    *current_fg = fg_key;
                }
                if bg_key != *current_bg {
                    if bg_key >= 0 {
                        line.push_str(&self.ansi_cached(bg_key, true));
                    } else {
                        line.push_str("\x1b[49m");
                    }
                    *current_bg = bg_key;
                }
                line.push_str(text);
            };

            let mut column = 0usize;
            while column < width {
                let index = row * width + column;
                let cell = if text_active { cells.get(column) } else { None };
                let base_bg = cell
                    .and_then(|c| c.bg)
                    .filter(|_| background_fade < 1.0)
                    .map(|b| mix_rgb(b, self.background, background_fade));
                let halo_amount = raster.halo_amount.get(index).copied().unwrap_or(0.0);
                let cell_bg = if halo_amount > 0.0 {
                    let h = [
                        raster.halo_rgb[index * 3],
                        raster.halo_rgb[index * 3 + 1],
                        raster.halo_rgb[index * 3 + 2],
                    ];
                    Some(mix_rgb(base_bg.unwrap_or(self.background), h, halo_amount))
                } else {
                    base_bg
                };

                if let Some((h_row, h_start, ref h_text, h_klen, h_kcolor, h_color)) = hint
                    && row == h_row
                    && column >= h_start
                    && column < h_start + h_text.len()
                {
                    let offset = column - h_start;
                    let ch = &h_text[offset..offset + 1];
                    let color = if offset < h_klen { h_kcolor } else { h_color };
                    emit(
                        &mut line,
                        &mut current_fg,
                        &mut current_bg,
                        ch,
                        Some(color),
                        cell_bg,
                    );
                    column += 1;
                    continue;
                }

                let dots = raster.bits.get(index).copied().unwrap_or(0);
                if dots != 0 {
                    let step = LOGO_COLOR_STEP * f64::from(raster.counts[index]);
                    let color = [
                        (raster.rgb[index * 3] / step).round() * LOGO_COLOR_STEP,
                        (raster.rgb[index * 3 + 1] / step).round() * LOGO_COLOR_STEP,
                        (raster.rgb[index * 3 + 2] / step).round() * LOGO_COLOR_STEP,
                    ];
                    let mut buf = [0u8; 4];
                    let glyph = braille_char_safe(dots).encode_utf8(&mut buf);
                    emit(
                        &mut line,
                        &mut current_fg,
                        &mut current_bg,
                        glyph,
                        Some(color),
                        cell_bg,
                    );
                    column += 1;
                    continue;
                }

                let Some(cell) = cell else {
                    if let Some((g, fg)) = self.starfield(index, star_level, now) {
                        emit(
                            &mut line,
                            &mut current_fg,
                            &mut current_bg,
                            g,
                            Some(fg),
                            cell_bg,
                        );
                    } else {
                        emit(
                            &mut line,
                            &mut current_fg,
                            &mut current_bg,
                            " ",
                            None,
                            cell_bg,
                        );
                    }
                    column += 1;
                    continue;
                };

                let dust = (dissolve_time - cell.delay) / DUST_DURATION;
                if dust < 0.0
                    && cell.width == 2
                    && raster.bits.get(index + 1).copied().unwrap_or(0) == 0
                {
                    emit(
                        &mut line,
                        &mut current_fg,
                        &mut current_bg,
                        &cell.text,
                        Some(mix_rgb(cell.fg, self.background, text_fade)),
                        cell_bg,
                    );
                    column += 2;
                    continue;
                }
                if dust < 0.0 && cell.width == 1 {
                    emit(
                        &mut line,
                        &mut current_fg,
                        &mut current_bg,
                        &cell.text,
                        Some(mix_rgb(cell.fg, self.background, text_fade)),
                        cell_bg,
                    );
                    column += 1;
                    continue;
                }

                let dot_count = if dust < 0.0 {
                    cell.ink
                } else {
                    (cell.ink as f64 * (1.0 - clamp01(dust))).round() as usize
                };
                if dot_count == 0 {
                    if let Some((g, fg)) = self.starfield(index, star_level, now) {
                        emit(
                            &mut line,
                            &mut current_fg,
                            &mut current_bg,
                            g,
                            Some(fg),
                            cell_bg,
                        );
                    } else {
                        emit(
                            &mut line,
                            &mut current_fg,
                            &mut current_bg,
                            " ",
                            None,
                            cell_bg,
                        );
                    }
                    column += 1;
                    continue;
                }

                let mut bits = 0u8;
                let mut placed = 0usize;
                for attempt in 0..32 {
                    if placed >= dot_count {
                        break;
                    }
                    let idx_bit = (hash(
                        cell.seed
                            .wrapping_mul(7919)
                            .wrapping_add(frame.wrapping_mul(131))
                            .wrapping_add(attempt),
                    ) * 8.0)
                        .floor() as usize;
                    let bit = DOT_BITS[idx_bit.min(7)];
                    if bits & bit != 0 {
                        continue;
                    }
                    bits |= bit;
                    placed += 1;
                }
                let fade = text_fade + (1.0 - text_fade) * clamp01(dust).powf(0.8);
                let mut buf = [0u8; 4];
                let glyph = braille_char_safe(bits).encode_utf8(&mut buf);
                emit(
                    &mut line,
                    &mut current_fg,
                    &mut current_bg,
                    glyph,
                    Some(mix_rgb(cell.fg, self.background, fade)),
                    cell_bg,
                );
                column += 1;
            }
            line.push_str("\x1b[0m");
            out.push(line);
        }
        out
    }

    fn elapsed(&self) -> f64 {
        self.start_time.elapsed().as_secs_f64()
    }

    fn exit_progress(&self) -> f64 {
        self.exit
            .as_ref()
            .map(|e| clamp01(e.start.elapsed().as_secs_f64() / EXIT_DURATION))
            .unwrap_or(0.0)
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(mut cb) = self.on_done.take() {
            cb();
        }
    }

    fn block_offsets(&mut self, time: f64) -> Vec<[f64; 3]> {
        let len = self.model.blocks.len();
        if time < PUZZLE_START {
            return vec![[0.0, 0.0, 0.0]; len];
        }
        let cycle = ((time - PUZZLE_START) / PUZZLE_CYCLE).floor() as usize;
        let local = time - PUZZLE_START - cycle as f64 * PUZZLE_CYCLE;
        if self.shuffle.as_ref().is_none_or(|(c, _)| *c != cycle) {
            self.shuffle = Some((cycle, shuffle_steps(&self.model, cycle)));
        }
        let steps = &self.shuffle.as_ref().unwrap().1;
        let offset = |pos: Cell3, idx: usize| -> [f64; 3] {
            let home = self.model.blocks[idx].home;
            [
                (pos[0] - home[0]) as f64,
                (pos[1] - home[1]) as f64,
                (pos[2] - home[2]) as f64,
            ]
        };
        let shuffle_end = PUZZLE_STEP * PUZZLE_STEPS as f64;
        if local < shuffle_end {
            let step = (local / PUZZLE_STEP).floor() as usize;
            let progress = smooth((local - step as f64 * PUZZLE_STEP) / PUZZLE_STEP);
            return steps[step]
                .iter()
                .enumerate()
                .map(|(i, from)| {
                    let a = offset(*from, i);
                    let b = offset(steps[step + 1][i], i);
                    [
                        a[0] + (b[0] - a[0]) * progress,
                        a[1] + (b[1] - a[1]) * progress,
                        a[2] + (b[2] - a[2]) * progress,
                    ]
                })
                .collect();
        }
        if local < shuffle_end + PUZZLE_RETURN {
            let u = (local - shuffle_end) / PUZZLE_RETURN;
            let remaining = 1.0 - smooth(u);
            let arc = (std::f64::consts::PI * clamp01(u)).sin() * 0.8;
            return steps[PUZZLE_STEPS]
                .iter()
                .enumerate()
                .map(|(i, pos)| {
                    let [x, y, z] = offset(*pos, i);
                    [
                        x * remaining,
                        y * remaining,
                        z * remaining + if i % 2 == 0 { arc } else { -arc },
                    ]
                })
                .collect();
        }
        vec![[0.0, 0.0, 0.0]; len]
    }

    fn fly_progress(&self, time: f64) -> f64 {
        smooth((time - FLY_START) / FLY_DURATION)
    }

    fn star_alpha(&self, time: f64) -> f64 {
        smooth((time - STARS_START) / STARS_FADE)
    }

    fn hint_alpha(&self, time: f64) -> f64 {
        smooth((time - FLY_START - FLY_DURATION) / HINT_FADE)
    }

    fn pose(&self, width: usize, height: usize, progress: f64, time: f64) -> Pose {
        let start_scale = if self.model.origin.is_some() {
            2.0 * (self.model.camera_distance - DEPTH / 2.0) / self.model.camera_distance
        } else {
            START_SCALE
        };
        let reach = self.model.radius
            * (self.model.camera_distance / (self.model.camera_distance - self.model.radius));
        let end_scale = start_scale.max(
            (width as f64 * 2.0 * self.model.width_share).min((height as f64 * 4.0 - 8.0) * 0.48)
                / reach,
        );
        let end_x = width as f64;
        let end_y = height as f64 * 2.0 - 2.0;
        let (start_x, start_y) = match self.model.origin {
            Some((col, row)) => (
                col as f64 * 2.0 + self.model.columns as f64,
                row as f64 * 4.0 + self.model.rows as f64,
            ),
            None => (end_x, end_y),
        };
        Pose {
            center_x: start_x + (end_x - start_x) * progress,
            center_y: start_y + (end_y - start_y) * progress,
            scale: start_scale * (end_scale / start_scale).powf(progress),
            yaw: spin_angle(time),
            pitch: 0.3 * spin_phase(time).sin() * progress,
            roll: 0.06 * (2.0 * spin_phase(time)).sin() * progress,
        }
    }

    fn hint(
        &self,
        width: usize,
        height: usize,
        alpha: f64,
    ) -> Option<(usize, usize, String, usize, Rgb, Rgb)> {
        if alpha <= 0.0 || height < 2 {
            return None;
        }
        let raw_key = get_keybindings()
            .get_keys("tui.select.cancel")
            .into_iter()
            .next()
            .map(|k| k.as_str().to_owned())
            .unwrap_or_else(|| "escape".to_owned());
        let key = format_key_text(&raw_key, KeyTextFormatOptions::default());
        let text = format!("{key} to return");
        if text.len() > width {
            return None;
        }
        let colors = current_theme().colors(&terminal_colors());
        Some((
            height - 2,
            (width - text.len()) / 2,
            text,
            key.len(),
            mix_rgb(
                self.background,
                to_rgb(colors.get("muted").copied().unwrap_or(Color::Indexed(8))),
                alpha,
            ),
            mix_rgb(
                self.background,
                to_rgb(colors.get("dim").copied().unwrap_or(Color::Indexed(8))),
                alpha,
            ),
        ))
    }

    fn starfield(&self, index: usize, star_level: f64, now: f64) -> Option<(&'static str, Rgb)> {
        if star_level <= 0.0 {
            return None;
        }
        let star = self.stars.get(index)?.as_ref()?;
        let flicker = ((0.5 + 0.5 * (now * star.speed + star.phase).sin()) * STAR_FLICKER_LEVELS)
            .round()
            / STAR_FLICKER_LEVELS;
        Some((
            star.glyph,
            mix_rgb(
                self.background,
                mix_rgb(self.foreground, star.tint, 0.5),
                star.strength * (0.7 + 0.3 * flicker) * star_level,
            ),
        ))
    }

    fn prepare_cells(&self, width: usize) -> Vec<Vec<ScreenCell>> {
        let mut cells = parse_screen(&self.screen, width, self.foreground, self.background);
        let height = self.terminal_rows.max(1);
        let (cx, cy) = match self.model.origin {
            Some((c, r)) => (
                c as f64 + self.model.columns as f64 / 2.0,
                r as f64 + self.model.rows as f64 / 4.0,
            ),
            None => (width as f64 / 2.0, height as f64 / 2.0),
        };
        let farthest = cx
            .max(width as f64 - cx)
            .hypot(cy.max(height as f64 - cy) * 2.0)
            .max(1.0);
        for (row, line) in cells.iter_mut().enumerate() {
            let mut owner_delay = 0.0f64;
            let mut owner_ink = 0usize;
            for (col, cell) in line.iter_mut().enumerate() {
                let seed = hash(row * 65_537 + col);
                if cell.width != 0 {
                    let dist = (col as f64 - cx).hypot((row as f64 - cy) * 2.0) / farthest;
                    owner_delay = FLY_START + dist * WAVE_SPREAD + seed * WAVE_JITTER;
                    owner_ink = glyph_ink(&cell.text, seed);
                }
                cell.delay = owner_delay;
                cell.seed = row * 65_537 + col;
                cell.ink = owner_ink;
            }
        }
        if let Some((oc, or)) = self.model.origin {
            for row in or..(or + self.model.rows.div_ceil(2)) {
                let Some(line) = cells.get_mut(row) else {
                    continue;
                };
                for col in oc..(oc + self.model.columns) {
                    if let Some(cell) = line.get_mut(col) {
                        cell.text = " ".to_owned();
                        cell.width = 1;
                        cell.ink = 0;
                        cell.bg = None;
                    }
                }
            }
        }
        cells
    }

    fn ansi_cached(&self, key: isize, is_background: bool) -> String {
        let cache_key = key * 2 + isize::from(is_background);
        if let Some(cached) = self.ansi_cache.borrow().get(&cache_key) {
            return cached.clone();
        }
        let color = rgb_color(
            ((key >> 16) & 255) as f64,
            ((key >> 8) & 255) as f64,
            (key & 255) as f64,
        )
        .unwrap_or(Color::Indexed(0));
        let value = if is_background {
            background_ansi(color, TerminalColorMode::Truecolor)
        } else {
            foreground_ansi(color, TerminalColorMode::Truecolor)
        };
        self.ansi_cache
            .borrow_mut()
            .insert(cache_key, value.clone());
        value
    }
}

fn prepare_stars(width: usize, height: usize) -> Vec<Option<Star>> {
    const STAR_GLYPHS: [&str; 8] = ["⠁", "⠈", "⠂", "⠐", "⠄", "⠠", "⡀", "⢀"];
    (0..width * height)
        .map(|index| {
            if hash(index * 3 + 0x51ed) >= STAR_DENSITY {
                return None;
            }
            let r = |salt: usize| hash(index * 7 + salt * 0x9e37);
            let glyph = STAR_GLYPHS[((r(1) * 8.0).floor() as usize).min(7)];
            let tint = STAR_TINTS[((r(2) * STAR_TINTS.len() as f64).floor() as usize).min(3)];
            Some(Star {
                glyph,
                tint,
                strength: 0.1 + r(3) * 0.12,
                phase: r(4) * std::f64::consts::TAU,
                speed: 0.4 + r(5) * 0.8,
            })
        })
        .collect()
}

fn pack_rgb(color: Rgb) -> isize {
    ((color[0].round() as isize) << 16)
        | ((color[1].round() as isize) << 8)
        | (color[2].round() as isize)
}

impl Component for EasterEgg3dAnimation {
    fn render(&self, width: usize) -> Vec<String> {
        let now = self.elapsed();
        if self.cells.is_empty() || self.screen_width != width {
            // Immutable render fallback: step with current snapshot
            let height = self.terminal_rows.max(1);
            let pose = self.pose(width, height, self.fly_progress(now), now);
            return self.render_internal(
                width,
                height,
                now,
                pose,
                self.hint_alpha(now),
                self.star_alpha(now),
                &vec![[0.0, 0.0, 0.0]; self.model.blocks.len()],
                now,
            );
        }
        let height = self.screen_height.max(1);
        let pose = self.pose(width, height, self.fly_progress(now), now);
        self.render_internal(
            width,
            height,
            now,
            pose,
            self.hint_alpha(now),
            self.star_alpha(now),
            &vec![[0.0, 0.0, 0.0]; self.model.blocks.len()],
            now,
        )
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.cancel") || kb.matches(data, "app.clear") {
            self.close();
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        if event.kind == MouseEventType::Click {
            self.close();
        }
        MouseResult {
            handled: true,
            changed: false,
            focus: false,
            capture: false,
        }
    }

    fn invalidate(&mut self) {
        self.screen_width = 0;
        self.screen_height = 0;
        self.ansi_cache.borrow_mut().clear();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpi_logo_and_armin_3d_animations_render_and_dismiss() {
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let done_flag = std::rc::Rc::clone(&done);
        let mut anim = EasterEgg3dAnimation::for_kind(
            EasterEgg3dKind::DpiLogo { column: 2, row: 1 },
            vec!["hello world".to_owned(), "second line".to_owned()],
            10,
            Box::new(move || done_flag.set(true)),
        );
        let lines = anim.render_at(30, 0.8);
        assert_eq!(lines.len(), 10);

        anim.handle_input("\x1b");
        anim.handle_input("\x1b");
        assert!(done.get());
    }
}
