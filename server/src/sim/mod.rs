//! The game's rules in Rust: the seeded random generator, the board and the bot, ported
//! from the game (tetris_coliseum godot/rng.gd, board.gd, bot.gd). The server's bot plays
//! with them; later they can check what players report. `content` holds the progress
//! rules (prices, rewards, quests), exported from the game.

pub mod board;
pub mod bot;
pub mod content;
pub mod rng;

use board::{Passive, Skill};
pub use content::content;

pub const SLOTS: usize = board::SHAPES.len();

/// A checked deck: what each of the 9 shapes fires, and the passive its skin brings.
#[derive(Clone, Debug, PartialEq)]
pub struct Deck {
    pub looks: Vec<String>,
    pub skills: [Option<Skill>; SLOTS],
    pub passives: [Option<Passive>; SLOTS],
}

impl Deck {
    /// Checks a deck the way the game's `Loadout.validate` does, except ownership (the
    /// caller checks that against the player's items). Returns the reason when it is refused.
    pub fn check(looks: &[String]) -> Result<Deck, String> {
        if looks.len() != SLOTS {
            return Err(format!("A deck has {SLOTS} skins, not {}", looks.len()));
        }
        let mut skills = [None; SLOTS];
        let mut passives = [None; SLOTS];
        let c = content();
        for (p, look) in looks.iter().enumerate() {
            let Some(skin) = c.block(look) else {
                return Err(format!("Unknown block skin: {look}"));
            };
            if !c.allow_duplicate_skins && *look != c.default_look && looks[..p].contains(look) {
                return Err(format!("{look} is in the deck twice"));
            }
            skills[p] = skin.skill();
            passives[p] = skin.passive();
        }
        Ok(Deck { looks: looks.to_vec(), skills, passives })
    }

    /// The bots' deck: each shape wears its own skill's basic skin, like offline bots.
    pub fn bot() -> Deck {
        let looks: Vec<String> = Skill::ALL.iter().map(|s| s.name().to_string()).collect();
        Deck::check(&looks).expect("basic skins exist")
    }
}

/// How an online match ended, for player A.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Win,
    Loss,
    Draw,
}

impl Outcome {
    pub fn flip(self) -> Outcome {
        match self {
            Outcome::Win => Outcome::Loss,
            Outcome::Loss => Outcome::Win,
            Outcome::Draw => Outcome::Draw,
        }
    }
}

/// The online win rule, for player A, or None while the match goes on. Higher score wins.
/// A player who tops out stops scoring; the other plays on until they pass that score
/// (win) or top out too. Equal scores are a draw (offline, the bot gets ties instead).
/// `time_up`: the match's time limit is over, so the scores decide now.
pub fn outcome(a_over: bool, a_score: i64, b_over: bool, b_score: i64, time_up: bool) -> Option<Outcome> {
    let settled = (a_over && b_over) || (a_over && b_score > a_score) || (b_over && a_score > b_score) || time_up;
    if !settled {
        return None;
    }
    Some(match a_score.cmp(&b_score) {
        std::cmp::Ordering::Greater => Outcome::Win,
        std::cmp::Ordering::Less => Outcome::Loss,
        std::cmp::Ordering::Equal => Outcome::Draw,
    })
}

#[cfg(test)]
mod tests {
    use super::board::{tuning, Board, Effect, Passive, Skill, GARBAGE, H, LEGACY_FREEZE_SECS, W};
    use super::bot::Bot;
    use super::*;

    /// Runs two bots against each other on a fixed 16 ms step, passing each board's
    /// effects to the other after every update: the same order as test.gd in the game.
    fn play_pair(a: &mut Board, c: &mut Board, ba: &mut Bot, bc: &mut Bot, both: bool) -> i64 {
        let mut frames = 0;
        fn pass(from: &mut Board, to: &mut Board) {
            for e in std::mem::take(&mut from.outbox) {
                to.apply(e);
            }
        }
        while frames < 225_000 && if both { !(a.over && c.over) } else { !(a.over || c.over) } {
            // The game's boards read each other's Redline pieces as they update.
            a.remote_redline = c.passive(Passive::Redline);
            a.update(0.016);
            pass(a, c);
            c.remote_redline = a.passive(Passive::Redline);
            c.update(0.016);
            pass(c, a);
            ba.update(a, 0.016);
            pass(a, c);
            bc.update(c, 0.016);
            pass(c, a);
            frames += 1;
        }
        frames
    }

    fn summary(frames: i64, a: &Board, c: &Board) -> [i64; 9] {
        [
            frames,
            a.score,
            c.score,
            a.lines as i64,
            c.lines as i64,
            a.sent as i64,
            c.sent as i64,
            a.piece_id as i64,
            c.piece_id as i64,
        ]
    }

    /// The same two bot matches as test.gd ("parity" there) give the same numbers: frames
    /// played, scores, lines, junk sent and pieces, for each board. When the rules change,
    /// both sides change and both tests are updated together.
    /// A board's recorded locks in a few numbers: how many, their fields summed with
    /// weights, and their times in ms summed. test.gd's `placements()` is the same.
    fn placements(b: &Board) -> [i64; 3] {
        let mut out = [b.placed.len() as i64, 0, 0];
        for p in &b.placed {
            out[1] += (p.x + 10 * p.y + 1000 * p.rot + 10_000 * p.drop) as i64 + 1_000_000 * p.applied as i64;
            out[2] += (p.t * 1000.0).round() as i64;
        }
        out
    }

    #[test]
    fn same_match_as_the_game() {
        let mut a = Board::new(7);
        let mut c = Board::new(7);
        a.record = true;
        c.record = true;
        let (mut ba, mut bc) = (Bot::new(0.22, 0.08, 1), Bot::new(0.22, 0.08, 2));
        let f = play_pair(&mut a, &mut c, &mut ba, &mut bc, false);
        assert_eq!(summary(f, &a, &c), [11928, 52026, 46406, 76, 71, 14, 13, 212, 213], "default decks");
        // The game reports the same locks the server replays (play/shadow.rs).
        assert_eq!([placements(&a), placements(&c)], [[211, 2619355605, 19998976], [212, 2682745933, 20237408]], "placements");

        let mut a = Board::new(99);
        let mut c = Board::new(99);
        a.set_loadout([Some(Skill::Freeze); 9], [Some(Passive::Frostbite); 9]);
        c.set_loadout([Some(Skill::Lift); 9], [None; 9]);
        let (mut ba, mut bc) = (Bot::new(0.15, 0.05, 3), Bot::new(0.3, 0.1, 4));
        let f = play_pair(&mut a, &mut c, &mut ba, &mut bc, true);
        assert_eq!(summary(f, &a, &c), [18372, 249956, 3584, 177, 16, 26, 1, 444, 58], "freeze set + gems vs lift set");
    }

    /// Parity over every mechanic: the same lines as test.gd in the game (SKILL_PARITY,
    /// PASSIVE_PARITY). Board A wears one skill on all 9 shapes (for a passive: its gem
    /// skin on all 9), board C the bots' deck; seed 11, until one board tops out. "none":
    /// no skill on A. A new skill or passive needs its line here and there.
    #[test]
    fn every_mechanic_as_the_game() {
        const SKILLS: &[(&str, [i64; 9])] = &[
            ("none", [8008, 37998, 34466, 66, 60, 6, 12, 161, 168]),
            ("drill", [14044, 58136, 91818, 81, 104, 7, 27, 307, 284]),
            ("shield", [9492, 54716, 51810, 79, 75, 10, 18, 190, 199]),
            ("quake", [8440, 62930, 42922, 85, 66, 13, 24, 179, 168]),
            ("mirror", [3648, 10078, 10980, 30, 30, 28, 8, 72, 74]),
            ("rush", [8008, 37998, 34326, 66, 60, 6, 12, 161, 168]),
            ("hook", [9384, 50914, 49452, 76, 75, 8, 16, 191, 196]),
            ("lift", [8802, 43642, 41820, 72, 68, 9, 12, 179, 184]),
            ("freeze", [8951, 45280, 41996, 73, 68, 6, 12, 179, 188]),
            ("bomb", [15648, 83466, 132574, 96, 124, 13, 39, 341, 326]),
        ];
        const PASSIVES: &[(&str, [i64; 9])] = &[
            ("gunmetal", [14044, 72726, 91818, 81, 104, 7, 27, 307, 284]),
            ("bastion", [6564, 24182, 25952, 52, 49, 3, 16, 136, 136]),
            ("magma", [8440, 63048, 42922, 85, 66, 13, 24, 179, 168]),
            ("reflection", [3648, 10078, 10980, 30, 30, 28, 8, 72, 74]),
            ("redline", [8008, 37998, 34284, 66, 60, 6, 12, 161, 168]),
            ("vine", [9846, 51992, 51736, 78, 77, 7, 16, 200, 204]),
            ("arcane", [5751, 18136, 27164, 43, 51, 17, 19, 116, 118]),
            ("frostbite", [8951, 45306, 41996, 73, 68, 6, 12, 179, 188]),
            ("nova", [15232, 63100, 98560, 84, 110, 8, 23, 338, 308]),
        ];
        fn play(skill: Option<Skill>, passive: Option<Passive>) -> [i64; 9] {
            let mut a = Board::new(11);
            let mut c = Board::new(11);
            a.set_loadout([skill; 9], [passive; 9]);
            let bots = Deck::bot();
            c.set_loadout(bots.skills, bots.passives);
            let (mut ba, mut bc) = (Bot::new(0.18, 0.04, 1), Bot::new(0.18, 0.04, 2));
            let f = play_pair(&mut a, &mut c, &mut ba, &mut bc, false);
            summary(f, &a, &c)
        }
        let line = |table: &[(&str, [i64; 9])], id: &str| table.iter().find(|l| l.0 == id).map(|l| l.1);
        let none = play(None, None);
        assert_eq!(Some(none), line(SKILLS, "none"), "no skill");
        for skill in Skill::ALL {
            let got = play(Some(skill), None);
            assert_eq!(Some(got), line(SKILLS, skill.name()), "{} set", skill.name());
            assert_ne!(got, none, "{} changes the match", skill.name());
        }
        for passive in Passive::ALL {
            let skin = content().skins.values().find(|s| s.passive() == Some(passive)).expect("a gem skin brings it");
            let got = play(skin.skill(), Some(passive));
            assert_eq!(Some(got), line(PASSIVES, passive.name()), "{} gems", passive.name());
            // As test.gd's SAME_AS_SET: Reflection needs a 3-line clear, and the Mirror match
            // ends before one.
            if passive != Passive::Reflection {
                assert_ne!(Some(got), line(SKILLS, &skin.skill), "{} changes the match", passive.name());
            }
        }
    }

    #[test]
    fn bot_vs_bot_match_has_a_result() {
        let mut a = Board::new(12345);
        let mut c = Board::new(12345);
        let (mut ba, mut bc) = (Bot::for_stage(30, 1), Bot::for_stage(5, 2));
        fn step(me: &mut Board, other: &mut Board, bot: &mut Bot) -> usize {
            me.update(0.016);
            bot.update(me, 0.016);
            for e in std::mem::take(&mut me.outbox) {
                other.apply(e);
            }
            me.fired.drain(..).count()
        }
        let mut fired = 0;
        let mut frames = 0;
        let limit = 600.0 / 0.016; // the default MATCH_MAX_SECS
        let result = loop {
            fired += step(&mut a, &mut c, &mut ba);
            fired += step(&mut c, &mut a, &mut bc);
            frames += 1;
            if let Some(r) = outcome(a.over, a.score, c.over, c.score, frames as f64 >= limit) {
                break r;
            }
        };
        assert_eq!(result, Outcome::Win, "the stage 30 bot beats the stage 5 bot ({} vs {})", a.score, c.score);
        assert!(c.over, "the weak bot topped out ({frames} frames)");
        assert!(a.lines + c.lines > 20, "lines cleared: {}", a.lines + c.lines);
        assert!(fired > 10, "skills fired: {fired}");
        assert!(a.sent + c.sent > 0, "junk sent");
    }

    #[test]
    fn win_rule() {
        assert_eq!(outcome(false, 500, false, 300, false), None, "both playing");
        assert_eq!(outcome(false, 500, true, 300, false), Some(Outcome::Win), "opponent out and behind");
        assert_eq!(outcome(false, 200, true, 300, false), None, "opponent out but ahead: keep playing");
        assert_eq!(outcome(false, 300, true, 300, false), None, "level: keep playing to pass it");
        assert_eq!(outcome(true, 200, true, 300, false), Some(Outcome::Loss), "both out, lower score");
        assert_eq!(outcome(true, 300, true, 300, false), Some(Outcome::Draw), "both out, same score: draw");
        assert_eq!(outcome(true, 200, false, 300, false), Some(Outcome::Loss), "out, and the opponent passed it");
        assert_eq!(outcome(false, 300, false, 300, true), Some(Outcome::Draw), "time up, level: draw");
        assert_eq!(outcome(false, 100, false, 300, true), Some(Outcome::Loss), "time up: scores decide");
        assert_eq!(Outcome::Win.flip(), Outcome::Loss);
    }

    #[test]
    fn junk_does_not_change_the_pieces() {
        let mut a = Board::new(5);
        let mut b = Board::new(5);
        b.apply(Effect::Junk(2));
        for _ in 0..20 {
            assert_eq!(a.typ, b.typ);
            assert_eq!(a.next, b.next);
            a.hard_drop();
            b.hard_drop();
            if a.over || b.over {
                break;
            }
        }
        assert!(b.grid.contains(&GARBAGE));
    }

    #[test]
    fn effects_go_to_the_outbox() {
        let freeze = tuning().freeze_secs;
        let mut b = Board::new(1);
        b.fire(Skill::Freeze, 2.0); // holds its own piece
        b.fire(Skill::Rush, 1.0);
        b.fire(Skill::Drill, 1.0); // works on its own board only
        b.receive_garbage(3);
        b.fire(Skill::Lift, 1.0);
        assert_eq!(b.outbox, vec![Effect::Rush(3.0), Effect::Junk(1)]);
        assert_eq!((b.pending_garbage, b.held), (2, freeze * 2.0));
        let mut o = Board::new(1);
        for e in b.outbox.drain(..) {
            o.apply(e);
        }
        o.apply(Effect::Rush(1.0));
        assert_eq!((o.rushed, o.pending_garbage), (4.0, 1), "rushes stack");

        // A held piece doesn't fall, but moves; then it falls again.
        let y = b.py;
        b.update(1.0);
        assert!(b.py == y && b.move_by(1, 0) && b.rotate(), "a held piece doesn't fall, but moves and turns");
        b.update(freeze * 2.0);
        b.update(1.0);
        assert!(b.held == 0.0 && b.py > y, "and falls again");

        // An older game's freeze stops the whole board, as it did.
        let mut f = Board::new(1);
        f.apply(Effect::Freeze(1.5));
        let y = f.py;
        f.update(1.0);
        assert!(f.py == y && !f.move_by(1, 0), "a frozen board doesn't fall or move");
    }

    /// Protocol 4 rules for a board replaying such a game: Freeze and Frostbite hit the
    /// opponent, a rush or mirror doesn't add to one already there.
    #[test]
    fn legacy_rules() {
        let mut b = Board::new(1);
        b.legacy = true;
        b.fire(Skill::Freeze, 2.0);
        b.fire(Skill::Rush, 1.0);
        assert_eq!((b.outbox.clone(), b.held), (vec![Effect::Freeze(board::LEGACY_FREEZE_SECS * 2.0), Effect::Rush(3.0)], 0.0));
        b.apply(Effect::Rush(3.0));
        b.apply(Effect::Rush(1.0));
        assert_eq!(b.rushed, 3.0, "the longer rush counts");
    }

    /// Mirrors of one clear add up; a later clear's replaces the waiting rows only if bigger.
    #[test]
    fn mirrors_add_up_within_one_clear() {
        let mut b = Board::new(1);
        b.fire(Skill::Mirror, 1.75);
        b.fire(Skill::Mirror, 1.0); // 2 + 1 rows
        b.hard_drop(); // the next lock: a new clear
        b.fire(Skill::Mirror, 1.0);
        b.fire(Skill::Mirror, 1.75); // 1 + 2 rows: not more than the 3 waiting
        let mut l = Board::new(1);
        l.legacy = true;
        l.fire(Skill::Mirror, 1.75);
        l.fire(Skill::Mirror, 1.0);
        // The mirror rows ride on the next attack: a 2-line clear sends 1 row plus them.
        for (board, want) in [(&mut b, 1 + 3), (&mut l, 1 + 2)] {
            board.pending_garbage = 0;
            for x in 0..W {
                board.grid[(H - 1) * W + x] = GARBAGE;
                board.grid[(H - 2) * W + x] = GARBAGE;
            }
            board.grid[(H - 1) * W] = 0;
            board.grid[(H - 2) * W] = 0;
            board.outbox.clear();
            board.typ = 0; // the I, stood up in column 0
            board.cells = board::rotate_cells(&board::shape_cells(0), board::shape_size(0));
            board.px = -2;
            board.py = 0;
            board.hard_drop();
            let sent: i32 = board.outbox.iter().map(|e| if let Effect::Junk(r) = e { *r } else { 0 }).sum();
            assert_eq!(sent, want, "legacy {}", board.legacy);
        }
    }

    #[test]
    fn clearing_a_piece_fires_its_skill() {
        let mut k = Board::new(1);
        for x in 3..W {
            k.grid[(H - 1) * W + x] = GARBAGE;
        }
        k.typ = 7; // the flat 3-line fills the gap
        k.cells = board::shape_cells(7);
        k.px = 0;
        k.py = 0;
        k.hard_drop();
        assert_eq!(k.lines, 1);
        assert_eq!(k.fired, vec![(Skill::Freeze, 1.0)]);
        assert!(k.outbox.is_empty() && k.held == tuning().freeze_secs, "Freeze holds its own piece");
    }

    /// Freeze fires once a lock, however many Freeze pieces go: freeze_secs for every W
    /// blocks the lock's chain destroyed, Bomb's blast included. As test.gd checks it.
    #[test]
    fn freeze_fires_once_a_lock_by_blocks_destroyed() {
        // Two locked pieces on the bottom row right of a gap, then a Freeze 3-line fills it.
        let board = |right: usize, legacy: bool| {
            let mut b = Board::new(1);
            b.legacy = legacy;
            for x in 3..W {
                let (id, shape) = if x < 6 { (100, 7) } else { (101, right) };
                b.grid[(H - 1) * W + x] = shape as i32 + 1 + board::OWNER * id;
                if !b.alive.contains(&(id, shape)) {
                    b.alive.push((id, shape));
                }
            }
            b.typ = 7;
            b.cells = board::shape_cells(7);
            b.px = 0;
            b.py = 0;
            b
        };
        let mut three = board(7, false);
        three.hard_drop();
        assert_eq!(three.fired, vec![(Skill::Freeze, 1.0)], "three Freeze pieces: one freeze");
        assert_eq!(three.held, tuning().freeze_secs, "9 blocks: one row's worth");
        let mut chain = board(8, false); // the right one is a Bomb piece
        chain.grid[(H - 3) * W + 4] = GARBAGE; // two junk blocks above, in the blast
        chain.grid[(H - 2) * W + 4] = GARBAGE;
        chain.hard_drop();
        assert_eq!(chain.fired, vec![(Skill::Bomb, 1.0), (Skill::Freeze, 1.0)]);
        assert!(chain.grid.iter().all(|&v| v == 0));
        assert_eq!(chain.held, tuning().freeze_secs * (11.0 / W as f64), "11 blocks destroyed");
        let mut old = board(7, true);
        old.hard_drop();
        assert_eq!(old.outbox, vec![Effect::Freeze(LEGACY_FREEZE_SECS); 3], "an older game: one freeze a piece");
        assert_eq!(old.held, 0.0);
        let mut run = Board::new(1);
        run.fire(Skill::Freeze, 1.0);
        run.fire(Skill::Freeze, 0.5);
        assert_eq!(run.held, tuning().freeze_secs, "onto a running freeze, a shorter one changes nothing");
        run.fire(Skill::Freeze, 2.0);
        assert_eq!(run.held, tuning().freeze_secs * 2.0, "a longer one replaces it");
    }

    #[test]
    fn gem_passives_can_be_turned_off() {
        let mut b = Board::new(1);
        b.set_loadout([Some(Skill::Shield); 9], [Some(Passive::Bastion); 9]);
        for _ in 0..3 {
            b.hard_drop(); // pieces wearing Bastion stay on the board
        }
        assert_eq!(b.passive(Passive::Bastion), 3);
        b.passives = false;
        assert_eq!(b.passive(Passive::Bastion), 0);
    }

    #[test]
    fn decks() {
        let ok: Vec<String> = ["default", "drill", "glacier", "nova", "default", "freeze", "freeze", "default", "drill"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let d = Deck::check(&ok).unwrap();
        assert_eq!(d.skills[0], None);
        assert_eq!(d.skills[2], Some(Skill::Freeze));
        assert_eq!((d.passives[3], d.passives[2]), (Some(Passive::Nova), None), "Nova brings its passive, Glacier none");
        assert!(Deck::check(&ok[..8]).is_err(), "8 skins");
        let mut bad = ok.clone();
        bad[4] = "arena".into(); // a board, not a block skin
        assert!(Deck::check(&bad).is_err());
        bad[4] = "nope".into();
        assert!(Deck::check(&bad).is_err());
        assert_eq!(Deck::bot().skills, Skill::ALL.map(Some));
    }
}
