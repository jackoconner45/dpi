// Animated Armin XBM easter egg component, ported from
// `modes/interactive/components/armin.ts`.

use std::any::Any;
use std::time::{SystemTime, UNIX_EPOCH};

use dpi_tui::component::Component;

use crate::modes::interactive::theme::theme::current_theme;

/// Pixel width of the Armin bitmap.
pub const ARMIN_WIDTH: usize = 31;
/// Pixel height of the Armin bitmap.
pub const ARMIN_HEIGHT: usize = 36;

const BYTES_PER_ROW: usize = ARMIN_WIDTH.div_ceil(8);
const DISPLAY_HEIGHT: usize = ARMIN_HEIGHT.div_ceil(2);

const BITS: [u8; 144] = [
    0xff, 0xff, 0xff, 0x7f, 0xff, 0xf0, 0xff, 0x7f, 0xff, 0xed, 0xff, 0x7f, 0xff, 0xdb, 0xff, 0x7f,
    0xff, 0xb7, 0xff, 0x7f, 0xff, 0x77, 0xfe, 0x7f, 0x3f, 0xf8, 0xfe, 0x7f, 0xdf, 0xff, 0xfe, 0x7f,
    0xdf, 0x3f, 0xfc, 0x7f, 0x9f, 0xc3, 0xfb, 0x7f, 0x6f, 0xfc, 0xf4, 0x7f, 0xf7, 0x0f, 0xf7, 0x7f,
    0xf7, 0xff, 0xf7, 0x7f, 0xf7, 0xff, 0xe3, 0x7f, 0xf7, 0x07, 0xe8, 0x7f, 0xef, 0xf8, 0x67, 0x70,
    0x0f, 0xff, 0xbb, 0x6f, 0xf1, 0x00, 0xd0, 0x5b, 0xfd, 0x3f, 0xec, 0x53, 0xc1, 0xff, 0xef, 0x57,
    0x9f, 0xfd, 0xee, 0x5f, 0x9f, 0xfc, 0xae, 0x5f, 0x1f, 0x78, 0xac, 0x5f, 0x3f, 0x00, 0x50, 0x6c,
    0x7f, 0x00, 0xdc, 0x77, 0xff, 0xc0, 0x3f, 0x78, 0xff, 0x01, 0xf8, 0x7f, 0xff, 0x03, 0x9c, 0x78,
    0xff, 0x07, 0x8c, 0x7c, 0xff, 0x0f, 0xce, 0x78, 0xff, 0xff, 0xcf, 0x7f, 0xff, 0xff, 0xcf, 0x78,
    0xff, 0xff, 0xdf, 0x78, 0xff, 0xff, 0xdf, 0x7d, 0xff, 0xff, 0x3f, 0x7e, 0xff, 0xff, 0xff, 0x7f,
];

/// Animation variant for [`ArminComponent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArminEffect {
    Typewriter,
    Scanline,
    Rain,
    Fade,
    Crt,
    Glitch,
    Dissolve,
}

impl ArminEffect {
    const ALL: [Self; 7] = [
        Self::Typewriter,
        Self::Scanline,
        Self::Rain,
        Self::Fade,
        Self::Crt,
        Self::Glitch,
        Self::Dissolve,
    ];
}

/// Returns whether pixel `(x, y)` of the Armin XBM is set in the foreground.
#[must_use]
pub fn is_armin_pixel(x: usize, y: usize) -> bool {
    if x >= ARMIN_WIDTH || y >= ARMIN_HEIGHT {
        return false;
    }
    let byte_index = y * BYTES_PER_ROW + (x / 8);
    let bit_index = x % 8;
    ((BITS[byte_index] >> bit_index) & 1) == 0
}

fn cell_char(x: usize, row: usize) -> char {
    let upper = is_armin_pixel(x, row * 2);
    let lower = is_armin_pixel(x, row * 2 + 1);
    match (upper, lower) {
        (true, true) => '█',
        (true, false) => '▀',
        (false, true) => '▄',
        (false, false) => ' ',
    }
}

fn build_final_grid() -> Vec<Vec<char>> {
    (0..DISPLAY_HEIGHT)
        .map(|row| (0..ARMIN_WIDTH).map(|x| cell_char(x, row)).collect())
        .collect()
}

fn empty_grid() -> Vec<Vec<char>> {
    vec![vec![' '; ARMIN_WIDTH]; DISPLAY_HEIGHT]
}

#[derive(Clone, Copy)]
struct RainDrop {
    y: isize,
    settled: usize,
}

enum EffectState {
    Typewriter {
        pos: usize,
    },
    Scanline {
        row: usize,
    },
    Rain {
        drops: Vec<RainDrop>,
    },
    Fade {
        positions: Vec<(usize, usize)>,
        idx: usize,
    },
    Crt {
        expansion: usize,
    },
    Glitch {
        phase: usize,
        glitch_frames: usize,
    },
    Dissolve {
        positions: Vec<(usize, usize)>,
        idx: usize,
    },
}

struct Rng(u64);

impl Rng {
    fn from_clock() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        Self(nanos.wrapping_mul(6364136223846793005).wrapping_add(1))
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 32) as u32
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u32() as usize) % upper
        }
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.gen_range(i + 1);
            slice.swap(i, j);
        }
    }
}

/// Animated Armin half-block greeting component.
pub struct ArminComponent {
    effect: ArminEffect,
    final_grid: Vec<Vec<char>>,
    current_grid: Vec<Vec<char>>,
    state: EffectState,
    rng: Rng,
    finished: bool,
}

impl Default for ArminComponent {
    fn default() -> Self {
        Self::new()
    }
}

impl ArminComponent {
    /// Creates an Armin banner choosing an animation effect randomly.
    #[must_use]
    pub fn new() -> Self {
        let mut rng = Rng::from_clock();
        let effect = ArminEffect::ALL[rng.gen_range(ArminEffect::ALL.len())];
        Self::with_effect(effect)
    }

    /// Creates an Armin banner using a deterministic initial `effect`.
    #[must_use]
    pub fn with_effect(effect: ArminEffect) -> Self {
        let mut rng = Rng::from_clock();
        let final_grid = build_final_grid();
        let mut current_grid = empty_grid();
        let state = match effect {
            ArminEffect::Typewriter => EffectState::Typewriter { pos: 0 },
            ArminEffect::Scanline => EffectState::Scanline { row: 0 },
            ArminEffect::Rain => EffectState::Rain {
                drops: (0..ARMIN_WIDTH)
                    .map(|_| RainDrop {
                        y: -(rng.gen_range(DISPLAY_HEIGHT * 2) as isize),
                        settled: 0,
                    })
                    .collect(),
            },
            ArminEffect::Fade => {
                let mut positions = all_positions();
                rng.shuffle(&mut positions);
                EffectState::Fade { positions, idx: 0 }
            }
            ArminEffect::Crt => EffectState::Crt { expansion: 0 },
            ArminEffect::Glitch => EffectState::Glitch {
                phase: 0,
                glitch_frames: 8,
            },
            ArminEffect::Dissolve => {
                let noise = [' ', '░', '▒', '▓', '█', '▀', '▄'];
                current_grid = (0..DISPLAY_HEIGHT)
                    .map(|_| {
                        (0..ARMIN_WIDTH)
                            .map(|_| noise[rng.gen_range(noise.len())])
                            .collect()
                    })
                    .collect();
                let mut positions = all_positions();
                rng.shuffle(&mut positions);
                EffectState::Dissolve { positions, idx: 0 }
            }
        };
        Self {
            effect,
            final_grid,
            current_grid,
            state,
            rng,
            finished: false,
        }
    }

    /// Selected animation effect.
    #[must_use]
    pub fn effect(&self) -> ArminEffect {
        self.effect
    }

    /// Frame interval in milliseconds corresponding to this effect (`60` fps for glitch, `30` fps otherwise).
    #[must_use]
    pub fn frame_interval_ms(&self) -> u64 {
        if self.effect == ArminEffect::Glitch {
            16
        } else {
            33
        }
    }

    /// Advances the animation by one frame and returns whether it has completed.
    pub fn tick(&mut self) -> bool {
        if self.finished {
            return true;
        }
        let done = match &mut self.state {
            EffectState::Typewriter { pos } => {
                let mut completed = false;
                for _ in 0..3 {
                    let row = *pos / ARMIN_WIDTH;
                    let x = *pos % ARMIN_WIDTH;
                    if row >= DISPLAY_HEIGHT {
                        completed = true;
                        break;
                    }
                    self.current_grid[row][x] = self.final_grid[row][x];
                    *pos += 1;
                }
                completed
            }
            EffectState::Scanline { row } => {
                if *row >= DISPLAY_HEIGHT {
                    true
                } else {
                    self.current_grid[*row] = self.final_grid[*row].clone();
                    *row += 1;
                    false
                }
            }
            EffectState::Rain { drops } => {
                let mut all_settled = true;
                self.current_grid = empty_grid();
                for (x, drop) in drops.iter_mut().enumerate().take(ARMIN_WIDTH) {
                    let settled_start = DISPLAY_HEIGHT.saturating_sub(drop.settled);
                    for row in settled_start..DISPLAY_HEIGHT {
                        self.current_grid[row][x] = self.final_grid[row][x];
                    }
                    if drop.settled >= DISPLAY_HEIGHT {
                        continue;
                    }
                    all_settled = false;
                    let mut target_row: Option<usize> = None;
                    let limit = DISPLAY_HEIGHT.saturating_sub(drop.settled);
                    for row in (0..limit).rev() {
                        if self.final_grid[row][x] != ' ' {
                            target_row = Some(row);
                            break;
                        }
                    }
                    drop.y += 1;
                    if drop.y >= 0 && (drop.y as usize) < DISPLAY_HEIGHT {
                        let dy = drop.y as usize;
                        if let Some(target) = target_row
                            && dy >= target
                        {
                            drop.settled = DISPLAY_HEIGHT - target;
                            drop.y = -(self.rng.gen_range(5) as isize) - 1;
                        } else {
                            self.current_grid[dy][x] = '▓';
                        }
                    }
                }
                all_settled
            }
            EffectState::Fade { positions, idx } => {
                let mut completed = false;
                for _ in 0..15 {
                    if *idx >= positions.len() {
                        completed = true;
                        break;
                    }
                    let (row, x) = positions[*idx];
                    self.current_grid[row][x] = self.final_grid[row][x];
                    *idx += 1;
                }
                completed
            }
            EffectState::Crt { expansion } => {
                let mid_row = DISPLAY_HEIGHT / 2;
                self.current_grid = empty_grid();
                let top = mid_row.saturating_sub(*expansion);
                let bottom = (mid_row + *expansion).min(DISPLAY_HEIGHT - 1);
                for row in top..=bottom {
                    self.current_grid[row] = self.final_grid[row].clone();
                }
                *expansion += 1;
                *expansion > DISPLAY_HEIGHT
            }
            EffectState::Glitch {
                phase,
                glitch_frames,
            } => {
                if *phase < *glitch_frames {
                    self.current_grid = self
                        .final_grid
                        .iter()
                        .map(|row| {
                            if self.rng.gen_range(10) < 3 {
                                let shift = self.rng.gen_range(ARMIN_WIDTH);
                                let mut rotated = row.clone();
                                rotated.rotate_left(shift);
                                rotated
                            } else if self.rng.gen_range(10) < 2 {
                                let swap_row = self.rng.gen_range(DISPLAY_HEIGHT);
                                self.final_grid[swap_row].clone()
                            } else {
                                row.clone()
                            }
                        })
                        .collect();
                    *phase += 1;
                    false
                } else {
                    self.current_grid = self.final_grid.clone();
                    true
                }
            }
            EffectState::Dissolve { positions, idx } => {
                let mut completed = false;
                for _ in 0..20 {
                    if *idx >= positions.len() {
                        completed = true;
                        break;
                    }
                    let (row, x) = positions[*idx];
                    self.current_grid[row][x] = self.final_grid[row][x];
                    *idx += 1;
                }
                completed
            }
        };
        if done {
            self.finished = true;
        }
        done
    }

    /// Immediately finishes the animation, displaying the final grid.
    pub fn complete(&mut self) {
        self.current_grid = self.final_grid.clone();
        self.finished = true;
    }
}

fn all_positions() -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(DISPLAY_HEIGHT * ARMIN_WIDTH);
    for row in 0..DISPLAY_HEIGHT {
        for x in 0..ARMIN_WIDTH {
            out.push((row, x));
        }
    }
    out
}

impl Component for ArminComponent {
    fn render(&self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let padding = 1usize;
        let available_width = width.saturating_sub(padding);
        let mut lines: Vec<String> = self
            .current_grid
            .iter()
            .map(|row| {
                let clipped: String = row.iter().take(available_width).collect();
                let pad_right = width.saturating_sub(padding + clipped.chars().count());
                format!(" {}{}", theme.fg("accent", &clipped), " ".repeat(pad_right))
            })
            .collect();
        let message = "ARMIN SAYS HI";
        let clipped_msg: String = message.chars().take(available_width).collect();
        let msg_pad_right = width.saturating_sub(padding + clipped_msg.chars().count());
        lines.push(format!(
            " {}{}",
            theme.fg("accent", &clipped_msg),
            " ".repeat(msg_pad_right)
        ));
        lines
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn armin_scanline_completes_to_final_grid_with_greeting() {
        let mut armin = ArminComponent::with_effect(ArminEffect::Scanline);
        for _ in 0..(DISPLAY_HEIGHT + 2) {
            armin.tick();
        }
        assert!(armin.tick());
        let lines = armin.render(40);
        assert_eq!(lines.len(), DISPLAY_HEIGHT + 1);
        assert!(lines.last().unwrap().contains("ARMIN SAYS HI"));
    }

    #[test]
    fn armin_xbm_dimensions_match_typescript() {
        assert_eq!(ARMIN_WIDTH, 31);
        assert_eq!(ARMIN_HEIGHT, 36);
        assert!(!is_armin_pixel(0, 0));
        assert!(!is_armin_pixel(31, 0));
    }
}
