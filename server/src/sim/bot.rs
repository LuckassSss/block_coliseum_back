//! The bot: the game's `Bot` (tetris_coliseum godot/bot.gd), line for line. It plays a
//! board one action per `step` seconds: rotate, slide, then hard drop. `blunder` is the
//! chance it drops a piece in a random spot.

use super::board::{clear_full_rows, drop_y, fits, rotate_cells, shape_size, Board, H, W};
use super::rng::SplitMix64;

pub struct Bot {
    pub step: f64,
    pub blunder: f64,
    rng: SplitMix64,
    planned_for: i32,
    rotations: i32,
    target_x: i32,
    timer: f64,
}

/// The campaign's difficulty for stage index `i` (0..49): `Campaign.difficulty` in the game.
fn difficulty(i: u32) -> f64 {
    let champion = i % 10 == 9;
    ((i + if champion { 3 } else { 0 }) as f64 / 49.0).clamp(0.0, 1.0)
}

/// Seconds between actions for stage index `i`: `Campaign.bot_step`.
pub fn stage_step(i: u32) -> f64 {
    1.0 / (2.0 + (12.0 - 2.0) * difficulty(i).powf(2.0))
}

/// Chance of a random drop for stage index `i`: `Campaign.bot_blunder`.
pub fn stage_blunder(i: u32) -> f64 {
    0.35 * (1.0 - difficulty(i)).powf(3.0)
}

impl Bot {
    pub fn new(step: f64, blunder: f64, seed: u64) -> Self {
        Bot { step, blunder, rng: SplitMix64::new(seed), planned_for: -1, rotations: 0, target_x: 0, timer: 0.0 }
    }

    /// A bot that plays like campaign stage `stage` (1..50).
    pub fn for_stage(stage: u32, seed: u64) -> Self {
        let i = stage.clamp(1, 50) - 1;
        Bot::new(stage_step(i), stage_blunder(i), seed)
    }

    pub fn update(&mut self, board: &mut Board, delta: f64) {
        if board.over {
            return;
        }
        self.timer += delta;
        if self.timer < self.step {
            return;
        }
        self.timer = 0.0;
        if self.planned_for != board.piece_id {
            self.plan(board);
        }
        if self.rotations > 0 {
            if board.rotate() {
                self.rotations -= 1;
            } else {
                board.hard_drop();
            }
        } else if board.px < self.target_x {
            if !board.move_by(1, 0) {
                board.hard_drop();
            }
        } else if board.px > self.target_x {
            if !board.move_by(-1, 0) {
                board.hard_drop();
            }
        } else {
            board.hard_drop();
        }
    }

    fn plan(&mut self, board: &Board) {
        self.planned_for = board.piece_id;
        let size = shape_size(board.typ);
        let mut c = board.cells.clone();
        let mut options = Vec::new();
        let mut best = (0, board.px);
        let mut best_score = f64::NEG_INFINITY;
        for r in 0..4 {
            for x in -size..W as i32 {
                if !fits(&board.grid, &c, x, board.py) {
                    continue;
                }
                let mut sim = board.grid.clone();
                let y = drop_y(&sim, &c, x, board.py);
                for &(vx, vy) in &c {
                    if y + vy >= 0 {
                        sim[(y + vy) as usize * W + (x + vx) as usize] = 1;
                    }
                }
                let s = evaluate(&mut sim);
                options.push((r, x));
                if s > best_score {
                    best_score = s;
                    best = (r, x);
                }
            }
            c = rotate_cells(&c, size);
        }
        if !options.is_empty() && self.rng.unit() < self.blunder {
            best = options[self.rng.range_int(0, options.len() as i32 - 1) as usize];
        }
        self.rotations = best.0;
        self.target_x = best.1;
    }
}

/// The "height / lines / holes / bumpiness" heuristic.
fn evaluate(g: &mut [i32]) -> f64 {
    let lines = clear_full_rows(g);
    let (mut agg, mut holes, mut bump, mut prev) = (0i32, 0i32, 0i32, -1i32);
    for x in 0..W {
        let mut h = 0i32;
        for y in 0..H {
            let filled = g[y * W + x] != 0;
            if filled && h == 0 {
                h = (H - y) as i32;
            } else if !filled && h > 0 {
                holes += 1;
            }
        }
        agg += h;
        if prev >= 0 {
            bump += (h - prev).abs();
        }
        prev = h;
    }
    -0.51 * agg as f64 + 0.76 * lines as f64 - 0.36 * holes as f64 - 0.18 * bump as f64
}
