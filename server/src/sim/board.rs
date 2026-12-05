//! One player's board: the rules of the game's `Board` (tetris_coliseum godot/board.gd),
//! line for line, so a match plays the same here as on the phone. Keep the two in step:
//! a change to the rules goes into both, and `tests::same_match_as_the_game` checks it.
//!
//! One difference: the game's offline boards change each other directly. Here a board
//! only puts its effects on the opponent into `outbox`, and whoever runs the match
//! passes them on with `apply` (see `play_pair` in the tests, and the match room).

use super::rng::SplitMix64;

pub const W: usize = 9;
pub const H: usize = 18;
pub const GARBAGE: i32 = 10;
pub const OWNER: i32 = 16;

pub const SHAPES: [&[&str]; 9] = [
    &["....", "XXXX", "....", "...."],
    &["XX", "XX"],
    &[".X.", "XXX", "..."],
    &[".XX", "XX.", "..."],
    &["XX.", ".XX", "..."],
    &["X..", "XXX", "..."],
    &["..X", "XXX", "..."],
    &["...", "XXX", "..."],
    &["X.", "XX"],
];
const LINE_SCORE: [i64; 5] = [0, 100, 300, 500, 800];
pub const ATTACK: [i32; 5] = [0, 0, 1, 2, 4];

const DRILL_BLOCKS: f64 = 4.0;
const SHIELD_ROWS: f64 = 2.0;
const QUAKE_COLUMNS: f64 = 3.0;
const RUSH_TIME: f64 = 3.0;
const HOOK_ROWS: f64 = 1.0;
const LIFT_ROWS: f64 = 1.0;
const FREEZE_TIME: f64 = 1.5;
const MIRROR_ROWS: f64 = 1.0;
const BOMB_RADIUS: f64 = 1.0;
const SET_TIERS: [(usize, f64); 3] = [(9, 1.0), (6, 0.5), (3, 0.25)];
const PASSIVE_MAX: i32 = 3;
const GUNMETAL_SCORE: f64 = 0.1;
const MAGMA_SLOW: f64 = 0.05;
const REDLINE_FAST: f64 = 0.05;
const VINE_EVERY: f64 = 20.0;
const ARCANE_EVERY: i32 = 4;
const FROSTBITE_EVERY: f64 = 10.0;
const FROSTBITE_TIME: f64 = 0.3;
const KICKS: [(i32, i32); 6] = [(0, 0), (-1, 0), (1, 0), (-2, 0), (2, 0), (0, -1)];

/// The 9 skills; by default each shape wears its own, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Skill {
    Drill,
    Shield,
    Quake,
    Mirror,
    Rush,
    Hook,
    Lift,
    Freeze,
    Bomb,
}

impl Skill {
    pub const ALL: [Skill; 9] = [
        Skill::Drill,
        Skill::Shield,
        Skill::Quake,
        Skill::Mirror,
        Skill::Rush,
        Skill::Hook,
        Skill::Lift,
        Skill::Freeze,
        Skill::Bomb,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Skill::Drill => "drill",
            Skill::Shield => "shield",
            Skill::Quake => "quake",
            Skill::Mirror => "mirror",
            Skill::Rush => "rush",
            Skill::Hook => "hook",
            Skill::Lift => "lift",
            Skill::Freeze => "freeze",
            Skill::Bomb => "bomb",
        }
    }

    pub fn from_name(s: &str) -> Option<Skill> {
        Skill::ALL.into_iter().find(|k| k.name() == s)
    }
}

/// An effect on the opponent's board.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Effect {
    Junk(i32),
    Freeze(f64),
    Rush(f64),
}

pub type Cells = Vec<(i32, i32)>;

#[derive(Clone, Debug)]
pub struct Board {
    pub grid: Vec<i32>,
    pub outbox: Vec<Effect>,
    /// The opponent's Redline (Rush gem) pieces on its board; set by whoever runs the match.
    pub remote_redline: i32,
    pub passives: bool,
    bag_rng: SplitMix64,
    junk_rng: SplitMix64,
    bag: Vec<usize>,
    pub next: usize,
    pub typ: usize,
    pub cells: Cells,
    pub px: i32,
    pub py: i32,
    pub piece_id: i32,
    pub score: i64,
    pub lines: i32,
    pub pending_garbage: i32,
    pub over: bool,
    fall_timer: f64,
    pub frozen: f64,
    pub rushed: f64,
    mirror: i32,
    /// Locked pieces with blocks still on the board, oldest first: (piece id, shape).
    alive: Vec<(i32, usize)>,
    /// Skills fired and their power, for whoever runs the match to show and empty.
    pub fired: Vec<(Skill, f64)>,
    pub unlocked: Vec<Skill>,
    pub skills: [Option<Skill>; 9],
    pub gems: [bool; 9],
    vine_timer: f64,
    vine_due: i32,
    frost_timer: f64,
    arcane_count: i32,
    pub sent: i32,
}

pub fn shape_cells(t: usize) -> Cells {
    let mut out = Vec::new();
    for (y, row) in SHAPES[t].iter().enumerate() {
        for (x, ch) in row.bytes().enumerate() {
            if ch == b'X' {
                out.push((x as i32, y as i32));
            }
        }
    }
    out
}

pub fn shape_size(t: usize) -> i32 {
    SHAPES[t].len() as i32
}

pub fn rotate_cells(c: &Cells, size: i32) -> Cells {
    c.iter().map(|&(x, y)| (size - 1 - y, x)).collect()
}

pub fn fits(g: &[i32], c: &Cells, x: i32, y: i32) -> bool {
    c.iter().all(|&(vx, vy)| {
        let (gx, gy) = (x + vx, y + vy);
        !(gx < 0 || gx >= W as i32 || gy >= H as i32) && (gy < 0 || g[gy as usize * W + gx as usize] == 0)
    })
}

pub fn drop_y(g: &[i32], c: &Cells, x: i32, mut y: i32) -> i32 {
    while fits(g, c, x, y + 1) {
        y += 1;
    }
    y
}

/// Removes full rows in place, returns how many were removed.
pub fn clear_full_rows(g: &mut [i32]) -> i32 {
    let mut write = H as i32 - 1;
    let mut cleared = 0;
    for read in (0..H as i32).rev() {
        let r = read as usize;
        if (0..W).all(|x| g[r * W + x] != 0) {
            cleared += 1;
            continue;
        }
        if write != read {
            for x in 0..W {
                g[write as usize * W + x] = g[r * W + x];
            }
        }
        write -= 1;
    }
    for y in 0..(write + 1) as usize {
        for x in 0..W {
            g[y * W + x] = 0;
        }
    }
    cleared
}

/// Strength of a skill fired by a clear of `rows` rows, worn on `worn` shapes.
pub fn set_power(worn: usize, rows: i32) -> f64 {
    for (shapes, growth) in SET_TIERS {
        if worn >= shapes {
            return 1.0 + growth * (rows.max(1) - 1) as f64;
        }
    }
    1.0
}

/// Godot's roundi: half away from zero.
fn roundi(x: f64) -> i32 {
    x.round() as i32
}

impl Board {
    pub fn new(seed: u64) -> Self {
        let mut r = SplitMix64::new(seed);
        let bag_rng = SplitMix64::new(r.next_u64());
        let junk_rng = SplitMix64::new(r.next_u64());
        let mut b = Board {
            grid: vec![0; W * H],
            outbox: Vec::new(),
            remote_redline: 0,
            passives: true,
            bag_rng,
            junk_rng,
            bag: Vec::new(),
            next: 0,
            typ: 0,
            cells: Vec::new(),
            px: 0,
            py: 0,
            piece_id: 0,
            score: 0,
            lines: 0,
            pending_garbage: 0,
            over: false,
            fall_timer: 0.0,
            frozen: 0.0,
            rushed: 0.0,
            mirror: 0,
            alive: Vec::new(),
            fired: Vec::new(),
            unlocked: Skill::ALL.to_vec(),
            skills: Skill::ALL.map(Some),
            gems: [false; 9],
            vine_timer: 0.0,
            vine_due: 0,
            frost_timer: 0.0,
            arcane_count: 0,
            sent: 0,
        };
        b.next = b.take();
        b.spawn();
        b
    }

    pub fn level(&self) -> i32 {
        self.lines / 8
    }

    pub fn set_loadout(&mut self, skills: [Option<Skill>; 9], gems: [bool; 9]) {
        self.skills = skills;
        self.gems = gems;
    }

    fn power(&self, skill: Skill, rows: i32) -> f64 {
        set_power(self.skills.iter().filter(|s| **s == Some(skill)).count(), rows)
    }

    /// How many gem pieces of `skill` sit on this board (up to 3).
    pub fn passive(&self, skill: Skill) -> i32 {
        if !self.passives || !self.unlocked.contains(&skill) {
            return 0;
        }
        let n = self.alive.iter().filter(|&&(_, t)| self.gems[t] && self.skills[t] == Some(skill)).count();
        (n as i32).min(PASSIVE_MAX)
    }

    fn take(&mut self) -> usize {
        if self.bag.is_empty() {
            self.bag = (0..SHAPES.len()).collect();
            for i in (1..self.bag.len()).rev() {
                let j = self.bag_rng.range_int(0, i as i32) as usize;
                self.bag.swap(i, j);
            }
        }
        self.bag.remove(0)
    }

    fn spawn(&mut self) {
        self.typ = self.next;
        self.next = self.take();
        self.cells = shape_cells(self.typ);
        self.px = (W as i32 - shape_size(self.typ)) / 2;
        let top = self.cells.iter().map(|c| c.1).min().unwrap_or(0).min(H as i32);
        self.py = -top;
        self.piece_id += 1;
        self.fall_timer = 0.0;
        if !fits(&self.grid, &self.cells, self.px, self.py) {
            self.over = true;
        }
    }

    pub fn update(&mut self, delta: f64) {
        if self.over {
            return;
        }
        if self.frozen > 0.0 {
            self.frozen = (self.frozen - delta).max(0.0);
            return;
        }
        self.rushed = (self.rushed - delta).max(0.0);
        self.tick_passives(delta);
        self.fall_timer += delta;
        let mut step = (0.8 - self.level() as f64 * 0.07).max(0.1) * (1.0 + MAGMA_SLOW * self.passive(Skill::Quake) as f64);
        if self.remote_redline > 0 {
            step /= 1.0 + REDLINE_FAST * self.remote_redline as f64;
        }
        if self.fall_timer >= if self.rushed > 0.0 { step / 2.0 } else { step } {
            self.fall_timer = 0.0;
            if !self.move_by(0, 1) {
                self.lock();
            }
        }
    }

    pub fn move_by(&mut self, dx: i32, dy: i32) -> bool {
        if self.over || self.frozen > 0.0 || !fits(&self.grid, &self.cells, self.px + dx, self.py + dy) {
            return false;
        }
        self.px += dx;
        self.py += dy;
        true
    }

    pub fn rotate(&mut self) -> bool {
        if self.over || self.frozen > 0.0 {
            return false;
        }
        let r = rotate_cells(&self.cells, shape_size(self.typ));
        for (kx, ky) in KICKS {
            if fits(&self.grid, &r, self.px + kx, self.py + ky) {
                self.cells = r;
                self.px += kx;
                self.py += ky;
                return true;
            }
        }
        false
    }

    pub fn hard_drop(&mut self) {
        if self.over || self.frozen > 0.0 {
            return;
        }
        let y = drop_y(&self.grid, &self.cells, self.px, self.py);
        self.score += 2 * (y - self.py) as i64;
        self.py = y;
        self.lock();
    }

    fn tick_passives(&mut self, delta: f64) {
        let vine = self.passive(Skill::Hook);
        if vine > 0 {
            self.vine_timer += delta * vine as f64;
            if self.vine_timer >= VINE_EVERY {
                self.vine_timer -= VINE_EVERY;
                self.vine_due += 1;
            }
        }
        let frost = self.passive(Skill::Freeze);
        if frost > 0 {
            self.frost_timer += delta * frost as f64;
            if self.frost_timer >= FROSTBITE_EVERY {
                self.frost_timer -= FROSTBITE_EVERY;
                self.outbox.push(Effect::Freeze(FROSTBITE_TIME));
            }
        }
    }

    pub fn receive_garbage(&mut self, rows: i32) {
        self.pending_garbage += rows;
        let arcane = self.passive(Skill::Lift);
        if arcane > 0 && rows > 0 {
            self.arcane_count += rows * arcane;
            let back = (self.arcane_count / ARCANE_EVERY).min(rows);
            self.arcane_count -= back * ARCANE_EVERY;
            if back > 0 {
                self.pending_garbage -= back;
                self.sent += back;
                self.outbox.push(Effect::Junk(back));
            }
        }
    }

    /// An effect from the opponent.
    pub fn apply(&mut self, e: Effect) {
        match e {
            Effect::Junk(rows) => self.receive_garbage(rows.max(0)),
            Effect::Freeze(secs) => self.frozen = self.frozen.max(secs),
            Effect::Rush(secs) => self.rushed = self.rushed.max(secs),
        }
    }

    /// Fires the skill of every piece with no blocks left, repeating for chains.
    fn fire_destroyed(&mut self, mut rows: i32) {
        while !self.over {
            let present: std::collections::HashSet<i32> =
                self.grid.iter().filter(|&&v| v >= OWNER).map(|&v| v / OWNER).collect();
            let gone: Vec<(i32, usize)> = self.alive.iter().copied().filter(|(id, _)| !present.contains(id)).collect();
            if gone.is_empty() {
                return;
            }
            for (id, t) in gone {
                self.alive.retain(|&(a, _)| a != id);
                if let Some(skill) = self.skills[t] {
                    if self.unlocked.contains(&skill) {
                        let p = self.power(skill, rows);
                        self.fire(skill, p);
                    }
                }
            }
            rows = 1;
        }
    }

    pub fn fire(&mut self, skill: Skill, p: f64) {
        self.fired.push((skill, p));
        match skill {
            Skill::Drill => {
                let (tx, ty) = self.top_block();
                let mut n = 0;
                for y in ty.max(0)..H as i32 {
                    let i = y as usize * W + tx as usize;
                    if n < roundi(DRILL_BLOCKS * p) && self.grid[i] != 0 {
                        self.grid[i] = 0;
                        n += 1;
                    }
                }
            }
            Skill::Shield => {
                self.pending_garbage = (self.pending_garbage - roundi(SHIELD_ROWS * p)).max(0);
            }
            Skill::Quake => {
                let mut holes: Vec<(i32, i32)> = (0..W)
                    .map(|x| {
                        let mut h = 0;
                        let mut seen = false;
                        for y in 0..H {
                            seen = seen || self.grid[y * W + x] != 0;
                            if seen && self.grid[y * W + x] == 0 {
                                h += 1;
                            }
                        }
                        (h, x as i32)
                    })
                    .collect();
                holes.sort();
                holes.reverse();
                let take = (W as i32).min(roundi(QUAKE_COLUMNS * p)).max(0) as usize;
                for &(h, x) in holes.iter().take(take) {
                    if h == 0 {
                        break;
                    }
                    let x = x as usize;
                    let mut write = H as i32 - 1;
                    for y in (0..H).rev() {
                        let v = self.grid[y * W + x];
                        if v != 0 {
                            self.grid[y * W + x] = 0;
                            self.grid[write as usize * W + x] = v;
                            write -= 1;
                        }
                    }
                }
                let cleared = clear_full_rows(&mut self.grid);
                self.on_clear(cleared);
            }
            Skill::Mirror => self.mirror = self.mirror.max(roundi(MIRROR_ROWS * p)),
            Skill::Rush => self.outbox.push(Effect::Rush(RUSH_TIME * p)),
            Skill::Hook => self.pull_junk(roundi(HOOK_ROWS * p)),
            Skill::Lift => {
                let rows = roundi(LIFT_ROWS * p).min(self.pending_garbage);
                if rows > 0 {
                    self.pending_garbage -= rows;
                    self.outbox.push(Effect::Junk(rows));
                    self.sent += rows;
                }
            }
            Skill::Freeze => self.outbox.push(Effect::Freeze(FREEZE_TIME * p)),
            Skill::Bomb => {
                let (tx, ty) = self.top_block();
                let r = roundi(BOMB_RADIUS * p) + self.passive(Skill::Bomb);
                for y in ty - r..=ty + r {
                    for x in tx - r..=tx + r {
                        if x >= 0 && x < W as i32 && y >= 0 && y < H as i32 {
                            self.grid[y as usize * W + x as usize] = 0;
                        }
                    }
                }
            }
        }
    }

    /// Pulls out the lowest `n` junk rows; everything above drops down.
    fn pull_junk(&mut self, n: i32) {
        for _ in 0..n {
            let Some(row) = (0..H).rev().find(|&y| self.grid[y * W..y * W + W].contains(&GARBAGE)) else {
                return;
            };
            for y in (1..=row).rev() {
                for x in 0..W {
                    self.grid[y * W + x] = self.grid[(y - 1) * W + x];
                }
            }
            self.grid[..W].fill(0);
        }
    }

    /// The highest block (leftmost on ties), or (0, H) when the board is empty.
    fn top_block(&self) -> (i32, i32) {
        match self.grid.iter().position(|&v| v != 0) {
            Some(i) => ((i % W) as i32, (i / W) as i32),
            None => (0, H as i32),
        }
    }

    fn lock(&mut self) {
        for &(vx, vy) in &self.cells {
            let gy = self.py + vy;
            if gy < 0 {
                self.over = true;
                return;
            }
            self.grid[gy as usize * W + (self.px + vx) as usize] = self.typ as i32 + 1 + OWNER * self.piece_id;
        }
        self.alive.push((self.piece_id, self.typ));
        let cleared = clear_full_rows(&mut self.grid);
        if cleared > 0 {
            self.on_clear(cleared);
            self.fire_destroyed(cleared);
        } else if self.pending_garbage > 0 {
            self.add_garbage(self.pending_garbage);
            self.pending_garbage = 0;
        }
        if !self.over {
            self.pull_junk(self.vine_due);
            self.vine_due = 0;
            self.spawn();
        }
    }

    /// Score and attack for `cleared` rows (by a piece or a skill).
    fn on_clear(&mut self, cleared: i32) {
        if cleared == 0 {
            return;
        }
        self.lines += cleared;
        let n = cleared.min(4) as usize;
        let base = LINE_SCORE[n] * (self.level() as i64 + 1);
        self.score += (base as f64 * (1.0 + GUNMETAL_SCORE * self.passive(Skill::Drill) as f64)).round() as i64;
        let mut attack = ATTACK[n] + if n >= 3 { self.passive(Skill::Mirror) } else { 0 };
        let cancel = attack.min(self.pending_garbage);
        self.pending_garbage -= cancel;
        attack -= cancel;
        if attack > 0 && self.mirror > 0 {
            attack += self.mirror;
            self.mirror = 0;
        }
        if attack > 0 {
            self.outbox.push(Effect::Junk(attack));
            self.sent += attack;
        }
    }

    fn add_garbage(&mut self, n: i32) {
        let rows = (n as usize).min(H);
        if self.grid[..rows * W].iter().any(|&v| v != 0) {
            self.over = true;
        }
        self.grid.copy_within(rows * W.., 0);
        let mut holes = vec![self.junk_rng.range_int(0, W as i32 - 1)];
        for _ in 0..self.passive(Skill::Shield) {
            let free: Vec<i32> = (0..W as i32).filter(|x| !holes.contains(x)).collect();
            holes.push(free[self.junk_rng.range_int(0, free.len() as i32 - 1) as usize]);
        }
        for y in H - rows..H {
            for x in 0..W {
                self.grid[y * W + x] = if holes.contains(&(x as i32)) { 0 } else { GARBAGE };
            }
        }
    }

    /// The grid as colors only (the piece ids stay on this board): what the opponent sees.
    pub fn colors(&self) -> Vec<u8> {
        self.grid.iter().map(|&v| (v % OWNER) as u8).collect()
    }
}
