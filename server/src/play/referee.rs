//! The room's referee for one player (DESIGN.md "Plan: network rework", #4a). Until the
//! server replays each player's pieces itself (#4b), it can't know their board, but it can
//! refuse what no game could send:
//! - scores and lines that go down, or grow faster than locked pieces allow;
//! - more locks than a fast player makes;
//! - junk that no cleared lines or skills paid for;
//! - freeze and rush without the skill that makes them, and skills the deck doesn't have.
//!
//! Every limit is generous: a real game never meets one (`a_bot_duel_is_never_refused`).
//!
//! The game sends one frame's messages in this order: effects, then skills fired, then
//! the board (main.gd `_online_step`). So an effect can arrive just before what pays for
//! it: the room holds it (`Verdict::Wait`) and asks again after the player's next messages.

use std::collections::BTreeMap;

use super::protocol::{BoardEvent, BoardState};
use crate::sim::{
    board::{set_power, tuning, Passive, Skill, H, LEGACY_FREEZE_SECS, W},
    Deck,
};

/// Locks a board may report: LOCK_BURST, plus LOCKS_PER_SEC each game second.
/// The fastest bot (stage 50) locks up to 3 pieces a second (`a_bot_duel_is_never_refused`).
const LOCKS_PER_SEC: f64 = 5.0;
const LOCK_BURST: f64 = 20.0;
/// The most blocks a piece has.
const PIECE_CELLS: i64 = 4;
/// The most points one cleared line earns before the level: LINE_SCORE[4] / 4.
const LINE_POINTS: i64 = 200;
/// Skill strength at most: a set's power for a 4-line clear.
const MOST_ROWS: i32 = 4;
const EPS: f64 = 1e-6;

/// What the room does with an effect or a skill.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    Send,
    /// Not paid for yet: hold it, and ask again after the player's next messages.
    Wait,
    Refuse(&'static str),
}

pub struct Referee {
    skills: [Option<Skill>; 9],
    passives: [Option<Passive>; 9],
    gem_passives: bool,
    grid: Vec<u8>,
    score: i64,
    lines: i32,
    /// Board reports whose grid changed: each is a lock (or a top-out). Boards the game
    /// never sent (`missed_boards`) count too.
    locks: i64,
    /// Of those, the missed ones since the last board report.
    unshown: i64,
    /// Junk rows sent to this board: they can be cleared too.
    junk_in: i64,
    /// Junk rows this player may still send.
    junk: i64,
    /// Freeze and rush the player's fired skills paid for: the skill and the most seconds.
    tickets: Vec<(Skill, f64)>,
    fired: BTreeMap<&'static str, i64>,
    frosts: i64,
    /// A protocol 4 or older game: its Freeze and Frostbite stop the opponent. Newer games
    /// keep them on their own board and never send a freeze; the room sets this.
    pub legacy: bool,
    /// Refusals by kind, for the room's log line.
    pub refused: BTreeMap<&'static str, u32>,
}

impl Referee {
    pub fn new(deck: &Deck, gem_passives: bool) -> Referee {
        Referee {
            skills: deck.skills,
            passives: deck.passives,
            gem_passives,
            grid: vec![0; W * H],
            score: 0,
            lines: 0,
            locks: 0,
            unshown: 0,
            junk_in: 0,
            junk: 0,
            tickets: Vec::new(),
            fired: BTreeMap::new(),
            frosts: 0,
            legacy: true,
            refused: BTreeMap::new(),
        }
    }

    /// The score that counts: the last one accepted.
    pub fn score(&self) -> i64 {
        self.score
    }

    /// Counts a refusal; true the first time this kind happens (the room logs it then).
    pub fn note(&mut self, why: &'static str) -> bool {
        let n = self.refused.entry(why).or_insert(0);
        *n += 1;
        *n == 1
    }

    fn worn(&self, s: Skill) -> usize {
        self.skills.iter().filter(|k| **k == Some(s)).count()
    }

    /// How many pieces of passive `p` can count at once: they are pieces on the board, so
    /// one skin in the deck can bring passive_max of them (0 with gem passives off).
    fn passive(&self, p: Passive) -> i64 {
        if self.gem_passives && self.passives.contains(&Some(p)) {
            tuning().passive_max as i64
        } else {
            0
        }
    }

    /// The game skipped `n` boards: after a reconnect it sends only its latest one (the
    /// room sees the gap in seqs). They count as locks, so the next board's numbers and
    /// the skills fired meanwhile aren't held back; never more than the lock speed limit
    /// allows at `t` (with room for the board that comes next).
    pub fn missed_boards(&mut self, n: i64, t: f64) {
        let room = (LOCK_BURST + LOCKS_PER_SEC * t).ceil() as i64 - 1 - self.locks;
        let n = n.min(room).max(0);
        self.locks += n;
        self.unshown += n;
    }

    /// A board report at game time `t`. Ok: what the opponent is shown, with the score and
    /// lines held to what the locks allow (the second value names what was held back).
    /// Err: a board no game could send; the room drops it.
    pub fn board(&mut self, mut s: BoardState, t: f64) -> Result<(BoardState, Option<&'static str>), &'static str> {
        s.check()?;
        let mut held = None;
        let most_redline = self.passive(Passive::Redline) as i32;
        if s.redline > most_redline {
            s.redline = most_redline;
            held = Some("redline");
        }
        let locked = s.grid != self.grid || self.unshown > 0;
        if locked {
            if self.locks as f64 >= LOCK_BURST + LOCKS_PER_SEC * t {
                return Err("too many locks");
            }
            self.locks += 1;
            self.grid.clone_from(&s.grid);
        }
        // Lines: each needs W blocks, from pieces or junk rows (a junk row has a hole).
        // +2 locks of slack: two pieces can lock in one frame, and the report counts one.
        let most_lines = if locked {
            ((PIECE_CELLS * (self.locks + 2) + (W as i64 - 1) * self.junk_in) / W as i64) as i32
        } else {
            self.lines
        };
        let lines = s.lines.clamp(self.lines, most_lines.max(self.lines));
        // Score: a hard drop per lock (+1 of slack, and the missed ones), plus the lines at
        // the level they reach.
        let d = (lines - self.lines) as i64;
        let level = (lines / 8) as i64;
        let gunmetal = 1.0 + tuning().gunmetal_score * self.passive(Passive::Gunmetal) as f64;
        let drops = 2 + std::mem::take(&mut self.unshown);
        let most_score = if locked {
            self.score + drops * (2 * H as i64) + ((d * LINE_POINTS * (level + 1)) as f64 * gunmetal).ceil() as i64 + d
        } else {
            self.score
        };
        let score = s.score.clamp(self.score, most_score);
        if lines != s.lines || score != s.score {
            held = Some(if lines < s.lines || score < s.score { "numbers grew too fast" } else { "numbers went down" });
        }
        // Junk earned: a clear of n rows sends at most n (ATTACK), plus Reflection on 3+.
        let reflection = self.passive(Passive::Reflection) * tuning().reflection_rows as i64;
        self.junk += d + if d > 0 { reflection * ((d + 2) / 3) } else { 0 };
        (s.lines, s.score) = (lines, score);
        self.lines = lines;
        self.score = score;
        Ok((s, held))
    }

    /// Junk the room delivered to this board.
    pub fn junk_arrived(&mut self, rows: i32) {
        self.junk_in += rows.max(0) as i64;
        if self.passive(Passive::Arcane) > 0 {
            self.junk += rows.max(0) as i64; // Arcane throws back part of it
        }
    }

    /// An effect on the opponent, or a skill that fired, at game time `t`.
    pub fn event(&mut self, e: &BoardEvent, t: f64) -> Verdict {
        if let Err(why) = e.check() {
            return Verdict::Refuse(why);
        }
        let tune = tuning();
        match e {
            BoardEvent::Junk { rows } => {
                if self.junk >= *rows as i64 {
                    self.junk -= *rows as i64;
                    Verdict::Send
                } else {
                    Verdict::Wait
                }
            }
            BoardEvent::Freeze { .. } if !self.legacy => Verdict::Refuse("freeze sent by a newer game"),
            BoardEvent::Freeze { secs } if self.passive(Passive::Frostbite) > 0 && *secs <= tune.frostbite_secs + EPS => {
                // Frostbite: a short freeze every frostbite_every / pieces game seconds.
                let most = 2.0 + t * self.passive(Passive::Frostbite) as f64 / tune.frostbite_every;
                if (self.frosts as f64) < most {
                    self.frosts += 1;
                    Verdict::Send
                } else {
                    Verdict::Refuse("frostbite too often")
                }
            }
            BoardEvent::Freeze { secs } => self.spend(Skill::Freeze, *secs),
            BoardEvent::Rush { secs } => self.spend(Skill::Rush, *secs),
            BoardEvent::SkillFired { skill, power } => {
                let skill = Skill::from_name(skill).expect("checked");
                let worn = self.worn(skill);
                if worn == 0 {
                    return Verdict::Refuse("skill not in the deck");
                }
                if *power > set_power(worn, MOST_ROWS) + EPS {
                    return Verdict::Refuse("skill too strong");
                }
                // A piece fires once, when its last block goes. Pieces come in bags of
                // all 9 shapes, so after n locks a shape has come at most ceil(n / 9)
                // times. The skill arrives before its lock's board: +2 locks of slack.
                let fired = self.fired.entry(skill.name()).or_insert(0);
                if *fired >= worn as i64 * ((self.locks + 2) / 9 + 1) {
                    return Verdict::Refuse("skills too often");
                }
                *fired += 1;
                let p = *power;
                match skill {
                    Skill::Mirror => self.junk += (tune.mirror_rows * p).round() as i64,
                    Skill::Lift => self.junk += (tune.lift_rows * p).round() as i64,
                    Skill::Freeze if self.legacy => self.tickets.push((Skill::Freeze, LEGACY_FREEZE_SECS * p)),
                    Skill::Rush => self.tickets.push((Skill::Rush, tune.rush_secs * p)),
                    _ => {}
                }
                Verdict::Send
            }
        }
    }

    /// A freeze or rush, paid for by a fired skill of the same kind.
    fn spend(&mut self, skill: Skill, secs: f64) -> Verdict {
        match self.tickets.iter().position(|&(k, most)| k == skill && secs <= most + EPS) {
            Some(i) => {
                self.tickets.remove(i);
                Verdict::Send
            }
            None => Verdict::Wait,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{
        board::{Board, Effect},
        bot::Bot,
        content,
        rng::SplitMix64,
    };

    /// A deck of block skins: each shape gets the skin `pick` chooses for it.
    fn deck(pick: impl Fn(usize) -> &'static str) -> Deck {
        let looks: Vec<String> = (0..9).map(|i| pick(i).to_string()).collect();
        Deck::check(&looks).unwrap()
    }

    fn board_of(b: &Board) -> BoardState {
        BoardState {
            grid: b.colors(),
            score: b.score,
            lines: b.lines,
            pending_junk: b.pending_garbage,
            over: b.over,
            redline: b.passive(Passive::Redline),
        }
    }

    /// One side of a duel: a board played by a bot, as a phone would run it.
    struct Player {
        board: Board,
        bot: Bot,
        referee: Referee,
        shown: (i32, bool, i32, i64),
        held: Vec<BoardEvent>,
        /// While away: the boards not sent, and the effects waiting for the reconnect, each
        /// with the boards missed before it.
        missed: i64,
        backlog: Vec<(i64, BoardEvent)>,
    }

    /// Two stage-50 bots play `secs` game seconds against each other, at 60 frames a
    /// second. Every frame, each side's messages go to its referee in the game's order
    /// (effects, skills fired, board), and what the referee lets through reaches the
    /// other board. Returns the refusals, the effects still held at the end, and the scores.
    /// `blackout`: side 0 drops its connection for this many seconds out of every 10, and
    /// when it's back only its latest board arrives (the game's resume), standing for the
    /// boards it missed.
    fn duel(d: [&Deck; 2], gem_passives: bool, seed: u64, secs: f64, blackout: f64) -> (Vec<&'static str>, usize, [i64; 2]) {
        let mut rng = SplitMix64::new(seed);
        let match_seed = rng.next_u64() >> 1;
        let mut players: Vec<Player> = (0..2)
            .map(|i| {
                let mut board = Board::new(match_seed);
                board.set_loadout(d[i].skills, d[i].passives);
                board.passives = gem_passives;
                Player {
                    board,
                    bot: Bot::for_stage(50, rng.next_u64()),
                    referee: Referee { legacy: false, ..Referee::new(d[i], gem_passives) }, // today's game
                    shown: (-1, false, -1, -1),
                    held: Vec::new(),
                    missed: 0,
                    backlog: Vec::new(),
                }
            })
            .collect();
        let dt = 1.0 / 60.0;
        let mut t = 0.0;
        let mut refused = Vec::new();
        while t < secs && !players.iter().any(|p| p.board.over) {
            t += dt;
            for i in 0..2 {
                let other_redline = players[1 - i].board.passive(Passive::Redline);
                let p = &mut players[i];
                p.board.remote_redline = other_redline;
                p.board.update(dt);
                p.bot.update(&mut p.board, dt);
                let mut msgs: Vec<BoardEvent> = p.board.outbox.drain(..).map(BoardEvent::from_effect).collect();
                msgs.extend(p.board.fired.drain(..).map(|(s, power)| BoardEvent::SkillFired { skill: s.name().into(), power }));
                let mut sent = Vec::new();
                let handle = |p: &mut Player, e: BoardEvent, sent: &mut Vec<BoardEvent>, refused: &mut Vec<&'static str>| {
                    match p.referee.event(&e, t) {
                        Verdict::Send => sent.push(e),
                        Verdict::Wait => p.held.push(e),
                        Verdict::Refuse(why) => refused.push(why),
                    }
                };
                let away = i == 0 && t % 10.0 < blackout;
                if away {
                    for e in msgs {
                        p.backlog.push((std::mem::take(&mut p.missed), e));
                    }
                    msgs = Vec::new();
                } else {
                    // Back: what waited goes first, in order, with the gaps the room sees.
                    let backlog = std::mem::take(&mut p.backlog);
                    msgs = backlog
                        .into_iter()
                        .map(|(missed, e)| {
                            p.referee.missed_boards(missed, t);
                            e
                        })
                        .chain(msgs)
                        .collect();
                }
                for e in msgs {
                    handle(p, e, &mut sent, &mut refused);
                    let held = std::mem::take(&mut p.held);
                    for e in held {
                        handle(p, e, &mut sent, &mut refused);
                    }
                }
                let now = (p.board.piece_id, p.board.over, p.board.pending_garbage, p.board.score);
                if now != p.shown && away {
                    p.shown = now;
                    p.missed += 1;
                } else if now != p.shown || (p.missed > 0 && !away) {
                    // Back: the latest board is sent, and the ones before it were missed.
                    let skipped = if now != p.shown { p.missed } else { p.missed - 1 };
                    if skipped > 0 {
                        p.referee.missed_boards(skipped, t);
                    }
                    p.missed = 0;
                    p.shown = now;
                    match p.referee.board(board_of(&p.board), t) {
                        Ok((_, Some(why))) | Err(why) => refused.push(why),
                        Ok((_, None)) => {}
                    }
                    let held = std::mem::take(&mut p.held);
                    for e in held {
                        handle(p, e, &mut sent, &mut refused);
                    }
                }
                let other = &mut players[1 - i];
                for e in sent {
                    if let Some(effect) = e.effect() {
                        if let Effect::Junk(rows) = effect {
                            other.referee.junk_arrived(rows);
                        }
                        other.board.apply(effect);
                    }
                }
            }
        }
        let held = players.iter().map(|p| p.held.len()).sum();
        (refused, held, [players[0].referee.score(), players[1].referee.score()])
    }

    fn skin_with(skill: &str, gem: bool) -> &'static str {
        let c = content();
        c.skins
            .iter()
            .find(|(id, s)| c.block(id).is_some() && s.skill == skill && s.passive.is_empty() != gem)
            .map(|(id, _)| id.as_str())
            .unwrap_or_else(|| panic!("a {} skin for {skill}", if gem { "gem" } else { "plain" }))
    }

    /// Real play, by the fastest bot, with every kind of deck: nothing is refused, nothing
    /// is left waiting, and the scores the room keeps are the boards' own.
    #[test]
    fn a_bot_duel_is_never_refused() {
        let skills = &content().skills;
        let basic = Deck::bot();
        let gems = deck(|i| skin_with(&skills[i], true));
        let mut decks = vec![(basic.clone(), basic.clone(), false), (gems.clone(), gems.clone(), true), (gems, basic, true)];
        // Full sets: one skill on every shape (the strongest skills), when the rules allow it.
        if content().allow_duplicate_skins {
            for s in ["freeze", "rush", "mirror", "lift", "quake"] {
                decks.push((deck(|_| skin_with(s, false)), Deck::bot(), false));
                decks.push((deck(|_| skin_with(s, true)), deck(|_| skin_with("lift", true)), true));
            }
        }
        for (n, (a, b, gem)) in decks.iter().enumerate() {
            for seed in 0..4 {
                let (refused, held, _) = duel([a, b], *gem, seed * 31 + n as u64, 300.0, 0.0);
                assert!(refused.is_empty(), "deck pair {n}, seed {seed}: refused {refused:?}");
                assert_eq!(held, 0, "deck pair {n}, seed {seed}: effects left waiting");
            }
        }
    }

    fn empty() -> BoardState {
        BoardState { grid: vec![0; W * H], score: 0, lines: 0, pending_junk: 0, over: false, redline: 0 }
    }

    /// A board with `n` blocks at the bottom: a new grid each time n changes.
    fn filled(n: usize, score: i64, lines: i32) -> BoardState {
        let mut b = empty();
        for c in b.grid.iter_mut().rev().take(n) {
            *c = 1;
        }
        b.score = score;
        b.lines = lines;
        b
    }

    #[test]
    fn junk_needs_cleared_lines() {
        let mut r = Referee::new(&Deck::bot(), false);
        assert_eq!(r.event(&BoardEvent::Junk { rows: 18 }, 1.0), Verdict::Wait, "one message can't top out the opponent");
        // 3 locks, then a report of 2 lines: 2 rows of junk paid for (ATTACK[2] is 1).
        for n in 1..=3 {
            r.board(filled(n, 0, 0), 1.0).unwrap();
        }
        let (shown, held) = r.board(filled(4, 300, 2), 1.0).unwrap();
        assert_eq!((shown.lines, held), (2, None));
        assert_eq!(r.event(&BoardEvent::Junk { rows: 2 }, 1.0), Verdict::Send);
        assert_eq!(r.event(&BoardEvent::Junk { rows: 1 }, 1.0), Verdict::Wait);
    }

    #[test]
    fn lines_and_score_are_held_to_the_locks() {
        let mut r = Referee::new(&Deck::bot(), false);
        let (shown, held) = r.board(filled(1, 999_999, 99), 1.0).unwrap();
        assert!(held.is_some());
        assert!(shown.lines <= 1 && shown.score < 1_000, "one lock: {} lines, {} points", shown.lines, shown.score);
        assert_eq!(r.score(), shown.score);
        // The same grid again: nothing locked, so nothing can grow.
        let (again, _) = r.board(filled(1, 999_999, 99), 1.0).unwrap();
        assert_eq!((again.lines, again.score), (shown.lines, shown.score));
        // Going down isn't allowed either.
        let (down, held) = r.board(filled(2, 0, 0), 1.0).unwrap();
        assert_eq!((down.score, down.lines, held), (shown.score, shown.lines, Some("numbers went down")));
        // Redline needs gem passives.
        let (red, _) = r.board(BoardState { redline: 3, ..filled(3, shown.score, shown.lines) }, 1.0).unwrap();
        assert_eq!(red.redline, 0);
    }

    #[test]
    fn locks_have_a_speed_limit() {
        let mut r = Referee::new(&Deck::bot(), false);
        let most = (LOCK_BURST + LOCKS_PER_SEC * 2.0) as usize;
        for n in 1..=most {
            assert!(r.board(filled(n, 0, 0), 2.0).is_ok(), "lock {n}");
        }
        assert_eq!(r.board(filled(most + 1, 0, 0), 2.0).unwrap_err(), "too many locks");
        assert!(r.board(filled(most + 1, 0, 0), 3.0).is_ok(), "a second later, a few more");
    }

    /// After a reconnect the game sends only its latest board: it stands for the boards
    /// it missed, so its numbers aren't held back.
    #[test]
    fn a_board_after_a_reconnect_counts_for_the_ones_missed() {
        let basic = Deck::bot();
        for seed in 0..6 {
            for blackout in [0.5, 2.0, 6.0] {
                let (refused, held, _) = duel([&basic, &basic], false, seed, 120.0, blackout);
                assert!(refused.is_empty(), "seed {seed}, {blackout} s away: refused {refused:?}");
                assert_eq!(held, 0);
            }
        }
    }

    /// Claiming many missed boards gets no more than the lock speed limit allows.
    #[test]
    fn missed_boards_are_held_to_the_lock_speed_limit() {
        let mut r = Referee::new(&Deck::bot(), false);
        r.missed_boards(1_000_000, 1.0);
        let (shown, held) = r.board(filled(4, 999_999, 99), 1.0).unwrap();
        let most = (LOCK_BURST + LOCKS_PER_SEC * 1.0) as i64;
        assert_eq!(held, Some("numbers grew too fast"));
        assert!(shown.lines as i64 <= PIECE_CELLS * (most + 2) / W as i64, "{} lines", shown.lines);
        assert!(shown.score < 30_000, "{} points", shown.score);
        assert_eq!(r.board(filled(5, 0, 0), 1.0).unwrap_err(), "too many locks", "the claim used up the locks");
    }

    #[test]
    fn freeze_and_rush_need_their_skill() {
        let mut r = Referee::new(&Deck::bot(), false);
        let freeze = BoardEvent::Freeze { secs: 1.5 };
        assert_eq!(r.event(&freeze, 1.0), Verdict::Wait, "no skill fired yet");
        let fired = BoardEvent::SkillFired { skill: "freeze".into(), power: 1.0 };
        assert_eq!(r.event(&fired, 1.0), Verdict::Send);
        assert_eq!(r.event(&BoardEvent::Freeze { secs: 6.0 }, 1.0), Verdict::Wait, "longer than that skill makes");
        assert_eq!(r.event(&freeze, 1.0), Verdict::Send);
        assert_eq!(r.event(&freeze, 1.0), Verdict::Wait, "one freeze per skill");
        assert_eq!(r.event(&BoardEvent::Rush { secs: 3.0 }, 1.0), Verdict::Wait, "a freeze doesn't pay for a rush");
        // Without gem passives there's no Frostbite: a short freeze needs the skill too.
        assert_eq!(r.event(&BoardEvent::Freeze { secs: 0.3 }, 1.0), Verdict::Wait);
    }

    #[test]
    fn skills_must_be_in_the_deck_and_not_too_strong_or_often() {
        let plain = Deck::check(&vec![content().default_look.clone(); 9]).unwrap();
        let mut r = Referee::new(&plain, false);
        if plain.skills.iter().all(Option::is_none) {
            let fired = BoardEvent::SkillFired { skill: "freeze".into(), power: 1.0 };
            assert_eq!(r.event(&fired, 1.0), Verdict::Refuse("skill not in the deck"));
        }
        let mut r = Referee::new(&Deck::bot(), false); // one shape each: power 1 at most
        let strong = BoardEvent::SkillFired { skill: "freeze".into(), power: 4.0 };
        assert_eq!(r.event(&strong, 1.0), Verdict::Refuse("skill too strong"));
        let fired = BoardEvent::SkillFired { skill: "freeze".into(), power: 1.0 };
        let mut sent = 0;
        while r.event(&fired, 1.0) == Verdict::Send {
            sent += 1;
        }
        assert_eq!(sent, 1, "before any lock, the freeze piece fired once at most");
        assert_eq!(r.event(&fired, 1.0), Verdict::Refuse("skills too often"));
    }

    #[test]
    fn frostbite_only_with_gem_passives_and_not_too_often() {
        let frost = deck(|_| skin_with("freeze", true));
        let mut r = Referee::new(&frost, true);
        let bite = BoardEvent::Freeze { secs: 0.3 };
        assert_eq!(r.event(&bite, 0.0), Verdict::Send);
        assert_eq!(r.event(&bite, 0.0), Verdict::Send);
        assert_eq!(r.event(&bite, 0.0), Verdict::Refuse("frostbite too often"));
        assert_eq!(r.event(&bite, 20.0), Verdict::Send, "later, again");
    }
}
