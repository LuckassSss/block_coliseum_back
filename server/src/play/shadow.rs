//! A player's board, replayed on the server (DESIGN.md "Plan: network rework", #4b). A
//! protocol 4 game reports each lock as a `placed` message; the shadow board locks the same
//! piece in the same spot, after the same incoming effects, so it knows the real score,
//! lines and effects.
//!
//! Shadow mode for now: nothing it finds changes the match. It logs where the game's own
//! reports differ (the first of each kind per player, with the room id, never the login),
//! and the match-end line gives each player's count. Once production shows ~0, the shadow
//! board's numbers and effects take over from the game's reports.
//!
//! What a placement must pass: the piece is the board's current one, it fits and rests
//! there, a hard drop fell through free rows, the board's clock never goes back nor runs
//! ahead of the room's, and no lock happens while a freeze it received still holds.
//! A placement that fails stops the replay for that player (the boards no longer match).

use std::collections::BTreeMap;

use crate::sim::{
    board::{Board, Effect, Placement},
    Deck,
};

/// Game seconds a game's clock may run ahead of the room's (frame timing), times the speed.
const CLOCK_SLACK: f64 = 0.5;
const EPS: f64 = 1e-3;

pub struct Shadow {
    room: String,
    side: usize,
    board: Board,
    /// Effects the room sent this player, in order; the board has applied the first `board.applied`.
    inbound: Vec<Effect>,
    /// The game time of the last lock.
    last_t: f64,
    /// Effects since the last board report: the shadow board's, and the ones the game sent.
    ours: Vec<Effect>,
    theirs: Vec<Effect>,
    /// Why the replay stopped, if it did.
    lost: Option<&'static str>,
    /// Disagreements by kind.
    off: BTreeMap<&'static str, u32>,
}

impl Shadow {
    /// `protocol`: the game's version; before 5 it plays the older rules (`Board::legacy`).
    pub fn new(room: &str, side: usize, seed: u64, deck: &Deck, gem_passives: bool, protocol: u32) -> Shadow {
        let mut board = Board::new(seed);
        board.set_loadout(deck.skills, deck.passives);
        board.passives = gem_passives;
        board.legacy = protocol < 5;
        Shadow {
            room: room.into(),
            side,
            board,
            inbound: Vec::new(),
            last_t: 0.0,
            ours: Vec::new(),
            theirs: Vec::new(),
            lost: None,
            off: BTreeMap::new(),
        }
    }

    /// For the match-end line: "ok", "N off", or "lost (why)" once the replay stopped.
    pub fn summary(&self) -> String {
        let n: u32 = self.off.values().sum();
        match self.lost {
            Some(why) => format!("lost ({why}), {n} off"),
            None if n == 0 => "ok".into(),
            None => format!("{n} off"),
        }
    }

    /// Counts a disagreement; the first of each kind is logged.
    fn note(&mut self, why: &'static str, piece: i32, detail: String) {
        let n = self.off.entry(why).or_insert(0);
        *n += 1;
        if *n == 1 {
            tracing::warn!(room = %self.room, side = self.side, why, piece, detail, "shadow board disagrees");
        }
    }

    /// An effect the room sent this player.
    pub fn incoming(&mut self, e: Effect) {
        self.inbound.push(e);
    }

    /// An effect the game sent to its opponent.
    pub fn event(&mut self, e: Effect) {
        if self.lost.is_none() {
            self.theirs.push(e);
        }
    }

    /// A lock the game reports, when the room's clock is at `clock` game seconds.
    pub fn placed(&mut self, p: &Placement, clock: f64, speed: f64) {
        if self.lost.is_some() {
            return;
        }
        if !p.t.is_finite() || p.t < self.last_t - EPS {
            self.note("clock went back", p.n, format!("t {} after {}", p.t, self.last_t));
        } else if p.t > clock + CLOCK_SLACK * speed {
            self.note("clock ahead", p.n, format!("t {} at room clock {clock:.2}", p.t));
        }
        let t = if p.t.is_finite() { p.t.max(self.last_t) } else { self.last_t };
        let have = self.board.applied as usize;
        let upto = p.applied.max(0) as usize;
        if upto < have || upto > self.inbound.len() {
            self.note("applied", p.n, format!("applied {upto}, had {have}, sent {}", self.inbound.len()));
        }
        for i in have..upto.min(self.inbound.len()) {
            let e = self.inbound[i];
            if let Effect::Freeze(secs) = e {
                // Applied after the last lock, so this lock waited the whole freeze out.
                if t - self.last_t < secs - EPS {
                    self.note("locked during a freeze", p.n, format!("{:.2} s after the last lock, frozen {secs}", t - self.last_t));
                }
            }
            self.board.apply(e);
        }
        self.board.advance(t - self.last_t);
        self.last_t = t;
        if let Err(why) = self.board.place(p) {
            self.note(why, p.n, format!("piece {} at ({}, {}) rot {} drop {}", self.board.typ, p.x, p.y, p.rot, p.drop));
            self.lost = Some(why);
            return;
        }
        self.ours.append(&mut self.board.outbox);
        self.board.fired.clear();
    }

    /// The game's board report: its numbers and the effects it sent since the last one
    /// must be what the replay got.
    pub fn report(&mut self, score: i64, lines: i32, over: bool) {
        if self.lost.is_some() {
            return;
        }
        let (n, s, l, o) = (self.board.piece_id, self.board.score, self.board.lines, self.board.over);
        if score != s {
            self.note("score", n, format!("game {score}, shadow {s}"));
        }
        if lines != l {
            self.note("lines", n, format!("game {lines}, shadow {l}"));
        }
        if over != o {
            self.note("over", n, format!("game {over}, shadow {o}"));
        }
        let ours = std::mem::take(&mut self.ours);
        let theirs = std::mem::take(&mut self.theirs);
        if !same_effects(&ours, &theirs) {
            self.note("effects", n, format!("game {theirs:?}, shadow {ours:?}"));
        }
    }

    /// The game says its board topped out.
    pub fn topped_out(&mut self) {
        if self.lost.is_none() && !self.board.over {
            self.note("over", self.board.piece_id, "game topped out, shadow didn't".into());
        }
    }
}

/// Seconds come through the game's JSON, which can round the last digits.
fn same_effects(a: &[Effect], b: &[Effect]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            (Effect::Junk(r), Effect::Junk(s)) => r == s,
            (Effect::Freeze(r), Effect::Freeze(s)) | (Effect::Rush(r), Effect::Rush(s)) => (r - s).abs() < 1e-6,
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::play::protocol::PROTOCOL_VERSION;
    use crate::sim::{board::Skill, bot::Bot};

    /// A bot plays a board that records its locks; the shadow replays them.
    /// The board keeps its effects in `outbox`.
    fn recorded(seed: u64, upto: usize) -> (Board, Vec<Placement>) {
        let mut b = Board::new(seed);
        b.record = true;
        let mut bot = Bot::new(0.1, 0.1, 5);
        while b.placed.len() < upto && !b.over {
            b.update(0.016);
            bot.update(&mut b, 0.016);
        }
        let placed = std::mem::take(&mut b.placed);
        (b, placed)
    }

    fn shadow(seed: u64) -> Shadow {
        Shadow::new("r", 0, seed, &Deck::bot(), false, PROTOCOL_VERSION)
    }

    /// Two bots play a match the way `sim::tests::play_pair` (and the game's test.gd) does;
    /// each side's locks, effects received and effects sent.
    fn duel(a: &mut Board, c: &mut Board, ba: &mut Bot, bc: &mut Bot) -> [(Vec<Effect>, Vec<Effect>); 2] {
        a.record = true;
        c.record = true;
        let mut log: [(Vec<Effect>, Vec<Effect>); 2] = Default::default();
        fn pass(from: &mut Board, to: &mut Board, log: &mut [(Vec<Effect>, Vec<Effect>); 2], f: usize) {
            for e in std::mem::take(&mut from.outbox) {
                to.apply(e);
                log[f].1.push(e);
                log[1 - f].0.push(e);
            }
        }
        let mut frames = 0;
        while frames < 225_000 && !(a.over && c.over) {
            a.update(0.016);
            pass(a, c, &mut log, 0);
            c.update(0.016);
            pass(c, a, &mut log, 1);
            ba.update(a, 0.016);
            pass(a, c, &mut log, 0);
            bc.update(c, 0.016);
            pass(c, a, &mut log, 1);
            frames += 1;
        }
        log
    }

    /// Replays a played board from its locks and the effects it got, as the game that
    /// played it (an older one for a legacy board).
    fn replay(b: &Board, deck: &Deck, passives: bool, got: &[Effect], sent: &[Effect], seed: u64) -> Shadow {
        let mut s = Shadow::new("r", 0, seed, deck, passives, if b.legacy { 4 } else { PROTOCOL_VERSION });
        for &e in got {
            s.incoming(e);
        }
        for p in &b.placed {
            s.placed(p, b.clock, 1.0);
        }
        for &e in sent {
            s.event(e);
        }
        s.report(b.score, b.lines, b.over);
        s
    }

    /// The pieces of a full bot match, replayed: the same boards, scores and effects, and
    /// not one check fires on honest play.
    #[test]
    fn a_bot_match_replays_exactly() {
        let bot = Deck::bot();
        let mut a = Board::new(7);
        let mut c = Board::new(7);
        let [la, lc] = duel(&mut a, &mut c, &mut Bot::new(0.22, 0.08, 1), &mut Bot::new(0.22, 0.08, 2));
        for (b, (got, sent)) in [(&a, &la), (&c, &lc)] {
            let s = replay(b, &bot, true, got, sent, 7);
            assert_eq!(s.summary(), "ok", "default decks");
            assert_eq!((s.board.grid.clone(), s.board.score, s.board.piece_id, s.board.sent), (b.grid.clone(), b.score, b.piece_id, b.sent));
        }
        assert!(a.placed.len() > 80 && la.0.len() > 10, "a real match: {} locks, {} effects", a.placed.len(), la.0.len());

        // Freeze on all 9 shapes against Lift. Protocol 4 rules: freezes the other board
        // must wait out. Today's: the freezes hold the Freeze board's own pieces.
        let freeze = Deck { skills: [Some(Skill::Freeze); 9], ..Deck::bot() };
        let lift = Deck { skills: [Some(Skill::Lift); 9], ..Deck::bot() };
        for legacy in [true, false] {
            let mut a = Board::new(99);
            let mut c = Board::new(99);
            a.legacy = legacy;
            c.legacy = legacy;
            a.set_loadout(freeze.skills, freeze.passives);
            c.set_loadout(lift.skills, lift.passives);
            let [la, lc] = duel(&mut a, &mut c, &mut Bot::new(0.15, 0.05, 3), &mut Bot::new(0.3, 0.1, 4));
            let freezes = lc.0.iter().filter(|e| matches!(e, Effect::Freeze(_))).count();
            if legacy {
                assert!(freezes > 5, "freezes reached the lift board");
            } else {
                assert_eq!(freezes, 0, "a freeze stays on its own board");
            }
            for (b, deck, (got, sent)) in [(&a, &freeze, &la), (&c, &lift, &lc)] {
                let s = replay(b, deck, true, got, sent, 99);
                assert_eq!(s.summary(), "ok", "freeze vs lift, legacy {legacy}");
                assert_eq!((s.board.grid.clone(), s.board.score, s.board.sent), (b.grid.clone(), b.score, b.sent));
            }
        }
    }

    /// A random player, with every input a person has (slides, turns, soft drops, waiting
    /// for gravity, hard drops) and random junk and freezes coming in: tucks, kicks and
    /// gravity locks replay too, and nothing honest is flagged.
    #[test]
    fn random_play_replays_exactly() {
        use crate::sim::rng::SplitMix64;
        for seed in 1..=20u64 {
            let mut b = Board::new(seed);
            b.record = true;
            let mut r = SplitMix64::new(seed * 31);
            let mut got = Vec::new();
            while !b.over && b.clock < 400.0 {
                b.update(0.016);
                match r.range_int(0, 99) {
                    0..=9 => _ = b.move_by(-1, 0),
                    10..=19 => _ = b.move_by(1, 0),
                    20..=27 => _ = b.rotate(),
                    28..=45 => _ = b.move_by(0, 1),
                    46 if r.range_int(0, 3) == 0 => b.hard_drop(),
                    47 if r.range_int(0, 20) == 0 => {
                        let e = if r.range_int(0, 2) == 0 { Effect::Freeze(1.5) } else { Effect::Junk(r.range_int(1, 3)) };
                        b.apply(e);
                        got.push(e);
                    }
                    _ => {}
                }
            }
            let mut s = Shadow::new("r", 0, seed, &Deck::bot(), false, PROTOCOL_VERSION);
            for &e in &got {
                s.incoming(e);
            }
            for p in &b.placed {
                s.placed(p, b.clock, 1.0);
            }
            for &e in &b.outbox {
                s.event(e);
            }
            s.report(b.score, b.lines, b.over);
            assert_eq!(s.summary(), "ok", "seed {seed}, {} locks", b.placed.len());
            assert_eq!(s.board.grid, b.grid, "seed {seed}");
            let soft = b.placed.iter().filter(|p| p.drop == 0).count();
            assert!(b.placed.len() > 12 && soft > 5, "seed {seed}: {} locks, {soft} without a hard drop", b.placed.len());
        }
    }

    #[test]
    fn a_real_game_replays_without_a_word() {
        let (b, placed) = recorded(3, 60);
        let mut s = shadow(3);
        for p in &placed {
            s.placed(p, 1e9, 1.0);
        }
        for &e in &b.outbox {
            s.event(e);
        }
        s.report(b.score, b.lines, b.over);
        assert_eq!(s.summary(), "ok");
        assert_eq!(s.board.grid, b.grid);
    }

    #[test]
    fn a_forged_placement_stops_the_replay() {
        let (_, placed) = recorded(3, 5);
        let mut s = shadow(3);
        s.placed(&placed[0], 1e9, 1.0);
        let mut p = placed[1].clone();
        p.y -= 3; // floating in the air
        s.placed(&p, 1e9, 1.0);
        assert_eq!(s.lost, Some("not resting"));
        assert!(s.summary().starts_with("lost (not resting)"));
        // Nothing more is checked after that.
        s.report(999_999, 99, false);
        assert_eq!(s.off.values().sum::<u32>(), 1);
    }

    #[test]
    fn more_points_than_the_locks_earn_are_noticed() {
        let (b, placed) = recorded(3, 10);
        let mut s = shadow(3);
        for p in &placed {
            s.placed(p, 1e9, 1.0);
        }
        for &e in &b.outbox {
            s.event(e);
        }
        s.report(b.score + 500, b.lines, false);
        assert_eq!(s.off.get("score"), Some(&1));
        assert!(s.lost.is_none());
    }

    #[test]
    fn checks_on_the_clock_and_freezes() {
        let (_, placed) = recorded(3, 3);
        let mut s = shadow(3);
        let mut first = placed[0].clone();
        first.t = 5.0;
        s.placed(&first, 2.0, 1.0); // the room is only 2 s in
        assert_eq!(s.off.get("clock ahead"), Some(&1));
        // A freeze arrives; the next lock comes 1 s later.
        s.incoming(Effect::Freeze(3.0));
        let mut second = placed[1].clone();
        second.t = 6.0;
        second.applied = 1;
        s.placed(&second, 1e9, 1.0);
        assert_eq!(s.off.get("locked during a freeze"), Some(&1));
        let mut third = placed[2].clone();
        third.t = 4.0;
        third.applied = 1;
        s.placed(&third, 1e9, 1.0);
        assert_eq!(s.off.get("clock went back"), Some(&1));
        assert!(s.lost.is_none(), "the pieces themselves were fine");
    }

    #[test]
    fn effects_must_match_what_the_game_sent() {
        let mut s = shadow(1);
        s.event(Effect::Junk(4));
        s.report(0, 0, false);
        assert_eq!(s.off.get("effects"), Some(&1));
    }
}
