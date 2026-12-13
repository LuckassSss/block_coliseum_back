//! One player's board: the rules of the game's `Board` (tetris_coliseum godot/board.gd),
//! line for line, so a match plays the same here as on the phone. Keep the two in step:
//! a change to the rules goes into both, and `tests::same_match_as_the_game` and
//! `tests::every_mechanic_as_the_game` check it. A new skill or passive: a variant in
//! `Skill` or `Passive`, its code in `fire` or where it works, its numbers in `Tuning`.
//!
//! One difference: the game's offline boards change each other directly. Here a board
//! only puts its effects on the opponent into `outbox`, and whoever runs the match
//! passes them on with `apply` (see `play_pair` in the tests, and the match room).
//!
//! Replays: a board can record each lock as a `Placement` (where the piece came to rest),
//! and `place` locks a recorded piece on another board with the same seed. The match room
//! replays each player's placements this way (play/shadow.rs).

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::content::{content, Content};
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

/// The gem passives, by the id content.json gives them; a gem skin names one. What each
/// does is code below (look for `Passive::`), its numbers are in `Tuning`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Passive {
    Gunmetal,
    Bastion,
    Magma,
    Reflection,
    Redline,
    Vine,
    Arcane,
    Frostbite,
    Nova,
}

impl Passive {
    pub const ALL: [Passive; 9] = [
        Passive::Gunmetal,
        Passive::Bastion,
        Passive::Magma,
        Passive::Reflection,
        Passive::Redline,
        Passive::Vine,
        Passive::Arcane,
        Passive::Frostbite,
        Passive::Nova,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Passive::Gunmetal => "gunmetal",
            Passive::Bastion => "bastion",
            Passive::Magma => "magma",
            Passive::Reflection => "reflection",
            Passive::Redline => "redline",
            Passive::Vine => "vine",
            Passive::Arcane => "arcane",
            Passive::Frostbite => "frostbite",
            Passive::Nova => "nova",
        }
    }

    pub fn from_name(s: &str) -> Option<Passive> {
        Passive::ALL.into_iter().find(|k| k.name() == s)
    }
}

/// The numbers skills and passives use, read once from content.json (skill_params,
/// set_tiers, passive_max, passives): the game's Board reads the same ones from its
/// catalog. Counts (rows thrown back, extra holes...) must be whole numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct Tuning {
    pub drill_blocks: f64,
    pub shield_rows: f64,
    pub quake_columns: f64,
    pub rush_secs: f64,
    pub hook_rows: f64,
    pub lift_rows: f64,
    pub freeze_secs: f64,
    pub mirror_rows: f64,
    pub bomb_radius: f64,
    pub set_tiers: Vec<(usize, f64)>,
    pub passive_max: i32,
    pub gunmetal_score: f64,
    pub bastion_holes: i32,
    pub magma_slow: f64,
    pub reflection_rows: i32,
    pub redline_fast: f64,
    pub vine_every: f64,
    pub arcane_every: i32,
    pub frostbite_every: f64,
    pub frostbite_secs: f64,
    pub nova_size: i32,
}

impl Tuning {
    /// Reads the numbers; the reason when one is missing or not usable. Every skill and
    /// passive in the content must be one this board has code for, and the other way round.
    pub fn new(c: &Content) -> Result<Tuning, String> {
        let names: Vec<&str> = Skill::ALL.iter().map(|s| s.name()).collect();
        let listed: Vec<&str> = c.skill_params.keys().map(String::as_str).collect();
        let mut sorted = names.clone();
        sorted.sort();
        if listed != sorted {
            return Err(format!("skill_params for {listed:?}, the board has {sorted:?}"));
        }
        let mut passives: Vec<&str> = Passive::ALL.iter().map(|p| p.name()).collect();
        passives.sort();
        let listed: Vec<&str> = c.passives.keys().map(String::as_str).collect();
        if listed != passives {
            return Err(format!("passives {listed:?}, the board has {passives:?}"));
        }
        let skill = |id: &str, name: &str| -> Result<f64, String> {
            c.skill_params.get(id).and_then(|p| p.get(name)).copied().filter(|v| v.is_finite() && *v >= 0.0)
                .ok_or(format!("skill {id}: no {name}"))
        };
        let passive = |id: &str, name: &str| -> Result<f64, String> {
            c.passives.get(id).and_then(|p| p.get(name)).copied().filter(|v| v.is_finite() && *v >= 0.0)
                .ok_or(format!("passive {id}: no {name}"))
        };
        let count = |id: &str, name: &str| -> Result<i32, String> {
            let v = passive(id, name)?;
            if v.fract() != 0.0 || v > 100.0 {
                return Err(format!("passive {id}: {name} must be a small whole number"));
            }
            Ok(v as i32)
        };
        let every = |id: &str, name: &str| -> Result<f64, String> {
            passive(id, name).and_then(|v| if v > 0.0 { Ok(v) } else { Err(format!("passive {id}: {name} must be above 0")) })
        };
        if c.set_tiers.windows(2).any(|w| w[0].worn <= w[1].worn) || c.passive_max < 0 {
            return Err("set_tiers must go from most shapes to fewest; passive_max >= 0".into());
        }
        let arcane_every = count("arcane", "every")?;
        if arcane_every == 0 {
            return Err("passive arcane: every must be above 0".into());
        }
        Ok(Tuning {
            drill_blocks: skill("drill", "blocks")?,
            shield_rows: skill("shield", "rows")?,
            quake_columns: skill("quake", "columns")?,
            rush_secs: skill("rush", "secs")?,
            hook_rows: skill("hook", "rows")?,
            lift_rows: skill("lift", "rows")?,
            freeze_secs: skill("freeze", "secs")?,
            mirror_rows: skill("mirror", "rows")?,
            bomb_radius: skill("bomb", "radius")?,
            set_tiers: c.set_tiers.iter().map(|t| (t.worn, t.growth)).collect(),
            passive_max: c.passive_max,
            gunmetal_score: passive("gunmetal", "score")?,
            bastion_holes: count("bastion", "holes")?,
            magma_slow: passive("magma", "slow")?,
            reflection_rows: count("reflection", "rows")?,
            redline_fast: passive("redline", "fast")?,
            vine_every: every("vine", "every")?,
            arcane_every,
            frostbite_every: every("frostbite", "every")?,
            frostbite_secs: passive("frostbite", "secs")?,
            nova_size: count("nova", "size")?,
        })
    }
}

/// The numbers, from content.json (checked when the server starts).
pub fn tuning() -> &'static Tuning {
    static TUNING: OnceLock<Tuning> = OnceLock::new();
    TUNING.get_or_init(|| Tuning::new(content()).expect("content.json is checked when it loads"))
}

/// How long an older game's Freeze stopped the opponent (protocol 4 and before), times
/// the set bonus. Today's Freeze holds the player's own piece (`Tuning::freeze_secs`).
pub const LEGACY_FREEZE_SECS: f64 = 1.5;

/// An effect on the opponent's board. Freeze only comes from older games (`Board::legacy`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Effect {
    Junk(i32),
    Freeze(f64),
    Rush(f64),
}

pub type Cells = Vec<(i32, i32)>;

/// One locked piece, as the game reports it: piece `n` (its piece id) rested at (x, y)
/// after `rot` turns, `drop` rows of it by a hard drop (2 points a row). `t`: the board's
/// game seconds at the lock. `applied`: incoming effects the board had applied by then.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Placement {
    pub n: i32,
    pub x: i32,
    pub y: i32,
    pub rot: i32,
    pub drop: i32,
    pub t: f64,
    pub applied: i32,
}

#[derive(Clone, Debug)]
pub struct Board {
    pub grid: Vec<i32>,
    pub outbox: Vec<Effect>,
    /// The opponent's Redline pieces on its board; set by whoever runs the match.
    pub remote_redline: i32,
    pub passives: bool,
    /// The rules of protocol 4 and before, for a board that replays such a game: Freeze
    /// stops the opponent for LEGACY_FREEZE_SECS, Frostbite freezes the opponent, and a rush
    /// or mirror doesn't add to one already there (the longer or bigger one counts). Off:
    /// today's rules, as the game plays them (DESIGN.md, Piece skills).
    pub legacy: bool,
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
    /// Seconds an older game's Freeze stops this board: nothing falls or moves.
    pub frozen: f64,
    /// Seconds left of this board's own Freeze: the piece doesn't fall, but moves and drops.
    pub held: f64,
    pub rushed: f64,
    mirror: i32,
    /// Rows the Mirrors of the current lock's clear added up to.
    mirror_chain: i32,
    /// Locked pieces with blocks still on the board, oldest first: (piece id, shape).
    pub(super) alive: Vec<(i32, usize)>,
    /// Skills fired and their power, for whoever runs the match to show and empty.
    pub fired: Vec<(Skill, f64)>,
    pub unlocked: Vec<Skill>,
    pub skills: [Option<Skill>; 9],
    /// The passive each shape's skin brings.
    pub shape_passives: [Option<Passive>; 9],
    vine_timer: f64,
    vine_due: i32,
    frost_timer: f64,
    arcane_count: i32,
    pub sent: i32,
    /// Turns since the piece spawned (0..3).
    pub rot: i32,
    /// Game seconds this board has run (frozen ones too).
    pub clock: f64,
    /// Incoming effects applied so far.
    pub applied: i32,
    /// Hard-drop rows of the piece locking now.
    drop_rows: i32,
    /// When `record` is on, every lock as a Placement, for whoever runs the board to empty.
    pub record: bool,
    pub placed: Vec<Placement>,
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
    for &(shapes, growth) in &tuning().set_tiers {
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
            legacy: false,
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
            held: 0.0,
            rushed: 0.0,
            mirror: 0,
            mirror_chain: 0,
            alive: Vec::new(),
            fired: Vec::new(),
            unlocked: Skill::ALL.to_vec(),
            skills: Skill::ALL.map(Some),
            shape_passives: [None; 9],
            vine_timer: 0.0,
            vine_due: 0,
            frost_timer: 0.0,
            arcane_count: 0,
            sent: 0,
            rot: 0,
            clock: 0.0,
            applied: 0,
            drop_rows: 0,
            record: false,
            placed: Vec::new(),
        };
        b.next = b.take();
        b.spawn();
        b
    }

    pub fn level(&self) -> i32 {
        self.lines / 8
    }

    pub fn set_loadout(&mut self, skills: [Option<Skill>; 9], passives: [Option<Passive>; 9]) {
        self.skills = skills;
        self.shape_passives = passives;
    }

    fn power(&self, skill: Skill, rows: i32) -> f64 {
        set_power(self.skills.iter().filter(|s| **s == Some(skill)).count(), rows)
    }

    /// How many pieces with passive `p` sit on this board (up to passive_max). A piece
    /// whose skill is locked has no passive.
    pub fn passive(&self, p: Passive) -> i32 {
        if !self.passives {
            return 0;
        }
        let n = self
            .alive
            .iter()
            .filter(|&&(_, t)| self.shape_passives[t] == Some(p) && self.skills[t].is_some_and(|s| self.unlocked.contains(&s)))
            .count();
        (n as i32).min(tuning().passive_max)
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
        self.rot = 0;
        self.fall_timer = 0.0;
        if !fits(&self.grid, &self.cells, self.px, self.py) {
            self.over = true;
        }
    }

    pub fn update(&mut self, delta: f64) {
        if self.over {
            return;
        }
        self.clock += delta;
        if self.frozen > 0.0 {
            self.frozen = (self.frozen - delta).max(0.0);
            return;
        }
        self.rushed = (self.rushed - delta).max(0.0);
        self.tick_passives(delta);
        if self.held > 0.0 {
            self.held = (self.held - delta).max(0.0);
            return;
        }
        self.fall_timer += delta;
        let mut step = (0.8 - self.level() as f64 * 0.07).max(0.1) * (1.0 + tuning().magma_slow * self.passive(Passive::Magma) as f64);
        if self.remote_redline > 0 {
            step /= 1.0 + tuning().redline_fast * self.remote_redline as f64;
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
                self.rot = (self.rot + 1) % 4;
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
        self.drop_rows = y - self.py;
        self.py = y;
        self.lock();
    }

    /// Game time passing between replayed locks: freeze, rush and the timed passives, as
    /// `update` runs them a frame at a time, but nothing falls. Close to the game's frames,
    /// not exact: the timed passives can be a frame off.
    pub fn advance(&mut self, secs: f64) {
        const FRAME: f64 = 1.0 / 60.0;
        let mut left = secs;
        while left > 1e-9 && !self.over {
            let d = left.min(FRAME);
            left -= d;
            self.clock += d;
            if self.frozen > 0.0 {
                self.frozen = (self.frozen - d).max(0.0);
                continue;
            }
            self.rushed = (self.rushed - d).max(0.0);
            self.tick_passives(d);
            self.held = (self.held - d).max(0.0);
        }
    }

    /// Locks the current piece where placement `p` says it came to rest. Err: no game could
    /// have put it there (the board is unchanged then). Not checked yet: that the piece
    /// could get there from where it spawned.
    pub fn place(&mut self, p: &Placement) -> Result<(), &'static str> {
        if self.over {
            return Err("placed after the end");
        }
        if p.n != self.piece_id {
            return Err("wrong piece");
        }
        if !(0..4).contains(&p.rot) {
            return Err("bad rotation");
        }
        let mut cells = shape_cells(self.typ);
        for _ in 0..p.rot {
            cells = rotate_cells(&cells, shape_size(self.typ));
        }
        if !fits(&self.grid, &cells, p.x, p.y) {
            return Err("doesn't fit");
        }
        if fits(&self.grid, &cells, p.x, p.y + 1) {
            return Err("not resting");
        }
        // A hard drop falls straight down through free rows. Kicks can lift a piece above
        // the spawn row, but never a board's height.
        let from = p.y - p.drop;
        if p.drop < 0 || from < -(H as i32) || !fits(&self.grid, &cells, p.x, from) || drop_y(&self.grid, &cells, p.x, from) != p.y {
            return Err("bad drop");
        }
        self.cells = cells;
        self.px = p.x;
        self.py = p.y;
        self.rot = p.rot;
        self.score += 2 * p.drop as i64;
        self.drop_rows = p.drop;
        self.lock();
        Ok(())
    }

    fn tick_passives(&mut self, delta: f64) {
        let t = tuning();
        let vine = self.passive(Passive::Vine);
        if vine > 0 {
            self.vine_timer += delta * vine as f64;
            if self.vine_timer >= t.vine_every {
                self.vine_timer -= t.vine_every;
                self.vine_due += 1;
            }
        }
        let frost = self.passive(Passive::Frostbite);
        if frost > 0 {
            self.frost_timer += delta * frost as f64;
            if self.frost_timer >= t.frostbite_every {
                self.frost_timer -= t.frostbite_every;
                if self.legacy {
                    self.outbox.push(Effect::Freeze(t.frostbite_secs));
                } else {
                    self.held += t.frostbite_secs;
                }
            }
        }
    }

    pub fn receive_garbage(&mut self, rows: i32) {
        self.pending_garbage += rows;
        let arcane = self.passive(Passive::Arcane);
        if arcane > 0 && rows > 0 {
            let every = tuning().arcane_every;
            self.arcane_count += rows * arcane;
            let back = (self.arcane_count / every).min(rows);
            self.arcane_count -= back * every;
            if back > 0 {
                self.pending_garbage -= back;
                self.sent += back;
                self.outbox.push(Effect::Junk(back));
            }
        }
    }

    /// An effect from the opponent.
    pub fn apply(&mut self, e: Effect) {
        self.applied += 1;
        match e {
            Effect::Junk(rows) => self.receive_garbage(rows.max(0)),
            Effect::Freeze(secs) => self.frozen = self.frozen.max(secs),
            Effect::Rush(secs) if self.legacy => self.rushed = self.rushed.max(secs),
            Effect::Rush(secs) => self.rushed += secs.max(0.0),
        }
    }

    /// Fires the skill of every piece with no blocks left, repeating for chains. Today's
    /// Freeze pieces don't fire here: true if any went, and the lock fires one Freeze.
    fn fire_destroyed(&mut self, mut rows: i32) -> bool {
        let mut froze = false;
        while !self.over {
            let present: std::collections::HashSet<i32> =
                self.grid.iter().filter(|&&v| v >= OWNER).map(|&v| v / OWNER).collect();
            let gone: Vec<(i32, usize)> = self.alive.iter().copied().filter(|(id, _)| !present.contains(id)).collect();
            if gone.is_empty() {
                break;
            }
            for (id, t) in gone {
                self.alive.retain(|&(a, _)| a != id);
                if let Some(skill) = self.skills[t].filter(|s| self.unlocked.contains(s)) {
                    if skill == Skill::Freeze && !self.legacy {
                        froze = true;
                    } else {
                        let p = self.power(skill, rows);
                        self.fire(skill, p);
                    }
                }
            }
            rows = 1;
        }
        froze
    }

    /// Blocks on the board (junk included).
    fn blocks(&self) -> usize {
        self.grid.iter().filter(|&&v| v != 0).count()
    }

    /// Fires `skill` at strength `p`. Today's Freeze: `p` is the blocks its lock destroyed in
    /// rows' worth (blocks / W), with no set bonus, so it's reported as power 1.
    pub fn fire(&mut self, skill: Skill, p: f64) {
        let t = tuning();
        let shown = if skill == Skill::Freeze && !self.legacy { 1.0 } else { p };
        self.fired.push((skill, shown));
        match skill {
            Skill::Drill => {
                let (tx, ty) = self.top_block();
                let mut n = 0;
                for y in ty.max(0)..H as i32 {
                    let i = y as usize * W + tx as usize;
                    if n < roundi(t.drill_blocks * p) && self.grid[i] != 0 {
                        self.grid[i] = 0;
                        n += 1;
                    }
                }
            }
            Skill::Shield => {
                self.pending_garbage = (self.pending_garbage - roundi(t.shield_rows * p)).max(0);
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
                let take = (W as i32).min(roundi(t.quake_columns * p)).max(0) as usize;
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
            Skill::Mirror if self.legacy => self.mirror = self.mirror.max(roundi(t.mirror_rows * p)),
            // The Mirrors of one clear add up; a later clear's replaces the waiting rows only
            // if bigger (a Mirror set piling up over many clears would send 20 rows at once).
            Skill::Mirror => {
                self.mirror_chain += roundi(t.mirror_rows * p);
                self.mirror = self.mirror.max(self.mirror_chain);
            }
            Skill::Rush => self.outbox.push(Effect::Rush(t.rush_secs * p)),
            Skill::Hook => self.pull_junk(roundi(t.hook_rows * p)),
            Skill::Lift => {
                let rows = roundi(t.lift_rows * p).min(self.pending_garbage);
                if rows > 0 {
                    self.pending_garbage -= rows;
                    self.outbox.push(Effect::Junk(rows));
                    self.sent += rows;
                }
            }
            Skill::Freeze if self.legacy => self.outbox.push(Effect::Freeze(LEGACY_FREEZE_SECS * p)),
            // Onto a running freeze the longer counts: adding up held strong players almost
            // all the time.
            Skill::Freeze => self.held = self.held.max(t.freeze_secs * p),
            Skill::Bomb => {
                let (tx, ty) = self.top_block();
                let r = roundi(t.bomb_radius * p) + t.nova_size * self.passive(Passive::Nova);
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
        if self.record {
            self.placed.push(Placement {
                n: self.piece_id,
                x: self.px,
                y: self.py,
                rot: self.rot,
                drop: self.drop_rows,
                t: self.clock,
                applied: self.applied,
            });
        }
        self.drop_rows = 0;
        self.mirror_chain = 0;
        for &(vx, vy) in &self.cells {
            let gy = self.py + vy;
            if gy < 0 {
                self.over = true;
                return;
            }
            self.grid[gy as usize * W + (self.px + vx) as usize] = self.typ as i32 + 1 + OWNER * self.piece_id;
        }
        self.alive.push((self.piece_id, self.typ));
        let blocks = self.blocks();
        let cleared = clear_full_rows(&mut self.grid);
        if cleared > 0 {
            self.on_clear(cleared);
            if self.fire_destroyed(cleared) {
                // One Freeze, sized by the blocks the whole chain destroyed.
                let rows = (blocks - self.blocks()) as f64 / W as f64;
                self.fire(Skill::Freeze, rows);
            }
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
        self.score += (base as f64 * (1.0 + tuning().gunmetal_score * self.passive(Passive::Gunmetal) as f64)).round() as i64;
        let mut attack = ATTACK[n] + if n >= 3 { tuning().reflection_rows * self.passive(Passive::Reflection) } else { 0 };
        let cancel = attack.min(self.pending_garbage);
        self.pending_garbage -= cancel;
        attack -= cancel;
        if attack > 0 && self.mirror > 0 {
            attack += self.mirror;
            self.mirror = 0;
            self.mirror_chain = 0;
        }
        let attack = attack.min(H as i32); // 18 rows, a full board, is the most one attack can do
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
        for _ in 0..tuning().bastion_holes * self.passive(Passive::Bastion) {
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
