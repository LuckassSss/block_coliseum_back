//! The game's rules as data: skill and gem-passive numbers, the set bonus, skins and prices,
//! stage rewards, unlocks, missions, daily and main quests. Written by the game's
//! export_content.gd (from its catalog, godot/content/*.json) into content.json, so nothing
//! is typed twice; the game's tests fail when this copy is out of date. Only the numbers
//! live here: texts and colors stay in the game. What skills and passives *do* is code
//! (board.rs), registered by id; `validate` checks every id here has its code.

use std::{collections::BTreeMap, sync::OnceLock};

use serde::Deserialize;

use super::board::{Passive, Skill, Tuning};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Block,
    Board,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Currency {
    Coins,
    Gems,
}

#[derive(Debug, Deserialize)]
pub struct Skin {
    pub kind: Kind,
    /// "" for none (the Default skin, and boards).
    pub skill: String,
    /// Per shape, for block skins.
    pub price: i64,
    pub currency: Currency,
    /// The gem passive it brings (a passives id), "" for none.
    #[serde(default)]
    pub passive: String,
}

impl Skin {
    pub fn skill(&self) -> Option<Skill> {
        Skill::from_name(&self.skill)
    }

    pub fn passive(&self) -> Option<Passive> {
        Passive::from_name(&self.passive)
    }
}

/// A mechanic's numbers by name: {"blocks": 4}.
pub type Params = BTreeMap<String, f64>;

#[derive(Debug, Deserialize)]
pub struct SetTier {
    /// Shapes wearing the skill, at least.
    pub worn: usize,
    /// Strength added per row cleared beyond the first.
    pub growth: f64,
}

#[derive(Debug, Deserialize)]
pub struct Stages {
    pub count: usize,
    pub per_arena: usize,
    /// Already-beaten stages pay this share of the reward.
    pub replay_share: f64,
    /// `Campaign.reward(i)` for every stage: the first win's coins.
    pub rewards: Vec<i64>,
}

/// Trophies for an online match's result (content/trophies.json); a total never goes
/// below 0. The trophy road's tiers are names for the game only.
#[derive(Debug, Deserialize)]
pub struct Trophies {
    pub win: i64,
    pub loss: i64,
    pub draw: i64,
    /// The bot's stage by the player's trophies, rising from 0.
    pub bots: Vec<BotStage>,
}

/// From `at` trophies on, the bot plays like campaign stage `stage`.
#[derive(Debug, Deserialize)]
pub struct BotStage {
    pub at: i64,
    pub stage: u32,
}

impl Trophies {
    /// The total after a match that ended `r` with `old` trophies.
    pub fn after(&self, old: i64, r: super::Outcome) -> i64 {
        let add = match r {
            super::Outcome::Win => self.win,
            super::Outcome::Loss => self.loss,
            super::Outcome::Draw => self.draw,
        };
        (old + add).max(0)
    }

    /// The campaign stage the bot plays like against a player with `trophies`.
    pub fn bot_stage(&self, trophies: i64) -> u32 {
        self.bots.iter().take_while(|b| b.at <= trophies).last().map_or(1, |b| b.stage)
    }
}

#[derive(Debug, Deserialize)]
pub struct Mission {
    pub stat: String,
    /// One per tier, rising.
    pub targets: Vec<i64>,
}

/// Something to do and what it pays: reach `target` in `stat`. Main quests, daily
/// quests and mission tiers are all goals; where the progress comes from (lifetime stats
/// or today's counts) is up to whoever claims it (`Profile::claim_goal`).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Goal {
    pub stat: String,
    pub target: i64,
    pub reward: Reward,
}

/// The stats the server counts, for goals to name: from match reports (REPORT_STATS, plus
/// `skill_<name>` for each skill) and from the profile itself.
pub const REPORT_STATS: [&str; 7] = ["played", "won", "lines", "sent", "quads", "skills", "best_score"];
pub const PROFILE_STATS: [&str; 4] = ["beaten", "owned", "deck_skills", "online_played"];

/// What one claim pays: coins, gems and skins. The same shape for every kind of reward.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct Reward {
    #[serde(default)]
    pub coins: i64,
    #[serde(default)]
    pub gems: i64,
    /// Block items "look@shape", or board ids. One already owned pays its price instead.
    #[serde(default)]
    pub skins: Vec<String>,
}

impl Reward {
    /// Both rewards together (paid as one).
    pub fn plus(&self, o: &Reward) -> Reward {
        Reward { coins: self.coins + o.coins, gems: self.gems + o.gems, skins: [&self.skins[..], &o.skins[..]].concat() }
    }
}

/// Every `every` mission claims is a new mission level, which pays `reward`.
#[derive(Debug, Deserialize)]
pub struct MissionLevel {
    pub every: i64,
    pub reward: Reward,
}

#[derive(Debug, Deserialize)]
pub struct Content {
    pub version: u32,
    pub shapes: usize,
    /// `Board.SKILLS` order.
    pub skills: Vec<String>,
    /// Each skill's numbers (read through `Tuning`).
    pub skill_params: BTreeMap<String, Params>,
    /// The set bonus, biggest first.
    pub set_tiers: Vec<SetTier>,
    /// Pieces of one passive that count, at most.
    pub passive_max: i32,
    /// Each gem passive's numbers, by id.
    pub passives: BTreeMap<String, Params>,
    pub skins: BTreeMap<String, Skin>,
    pub default_board: String,
    pub default_look: String,
    pub starter_skins: Vec<String>,
    pub allow_duplicate_skins: bool,
    pub stages: Stages,
    /// Skills unlocked from the start, then after each arena's champion in turn.
    pub unlocks: Vec<Vec<String>>,
    pub missions: Vec<Mission>,
    /// Claiming tier t pays mission_rewards[t].
    pub mission_rewards: Vec<Reward>,
    pub mission_level: MissionLevel,
    /// The pool daily quests are picked from, daily_count a day.
    pub daily: Vec<Goal>,
    pub daily_count: usize,
    /// For finishing all of a day's quests.
    pub daily_bonus: Reward,
    /// The main quests, done in order.
    pub main: Vec<Goal>,
    pub trophies: Trophies,
}

/// The rules, read from content.json once.
pub fn content() -> &'static Content {
    static CONTENT: OnceLock<Content> = OnceLock::new();
    CONTENT.get_or_init(|| {
        let c: Content = serde_json::from_str(include_str!("content.json")).expect("content.json is valid");
        if let Err(why) = c.validate() {
            panic!("content.json: {why}");
        }
        c
    })
}

impl Content {
    pub fn skin(&self, id: &str) -> Option<&Skin> {
        self.skins.get(id)
    }

    /// A block skin's look id.
    pub fn block(&self, look: &str) -> Option<&Skin> {
        self.skin(look).filter(|s| s.kind == Kind::Block)
    }

    /// Splits an item into its skin and shape: "glacier@7" -> (glacier, Some(7)), a board
    /// "midnight" -> (midnight, None). None when it isn't a real item.
    pub fn item(&self, id: &str) -> Option<(&Skin, Option<usize>)> {
        match id.split_once('@') {
            Some((look, shape)) => {
                let shape: usize = shape.parse().ok().filter(|&p| p < self.shapes)?;
                if shape.to_string() != id[look.len() + 1..] {
                    return None; // "glacier@07", "glacier@+7"
                }
                Some((self.block(look)?, Some(shape)))
            }
            None => self.skin(id).filter(|s| s.kind == Kind::Board).map(|s| (s, None)),
        }
    }

    /// What a new player owns: the free board and the starter block skins on every shape.
    pub fn default_owned(&self) -> Vec<String> {
        let mut out = vec![self.default_board.clone()];
        for look in &self.starter_skins {
            out.extend((0..self.shapes).map(|p| format!("{look}@{p}")));
        }
        out
    }

    /// Coins for a stage win: the full reward the first time, a share on replays.
    /// Rounds down like the game's `int(pay * REPLAY_SHARE)`.
    pub fn stage_pay(&self, stage: usize, first_win: bool) -> i64 {
        let full = self.stages.rewards[stage];
        if first_win {
            full
        } else {
            (full as f64 * self.stages.replay_share) as i64
        }
    }

    /// Index into `unlocks`: 0 = from the start, n = after arena n-1's champion.
    pub fn unlock_step(&self, skill: &str) -> usize {
        self.unlocks.iter().position(|u| u.iter().any(|s| s == skill)).unwrap_or(0)
    }

    /// The skills a player who has beaten `beaten` stages can buy and get quests for,
    /// in `Board.SKILLS` order.
    pub fn unlocked_skills(&self, beaten: usize) -> Vec<&str> {
        let step = beaten / self.stages.per_arena;
        self.skills.iter().map(String::as_str).filter(|s| self.unlock_step(s) <= step).collect()
    }

    /// Tier `tier` of mission `m` as a goal: its target, and that tier's reward.
    pub fn mission_goal(&self, m: &Mission, tier: usize) -> Option<Goal> {
        Some(Goal { stat: m.stat.clone(), target: *m.targets.get(tier)?, reward: self.mission_rewards.get(tier)?.clone() })
    }

    /// A stat a match report counts: what today's quests (and later events) can follow.
    pub fn is_report_stat(&self, stat: &str) -> bool {
        REPORT_STATS.contains(&stat) || stat.strip_prefix("skill_").is_some_and(|s| self.skills.iter().any(|k| k == s))
    }

    /// Any stat the server counts.
    pub fn is_stat(&self, stat: &str) -> bool {
        self.is_report_stat(stat) || PROFILE_STATS.contains(&stat)
    }

    /// Checks what the server relies on, so a bad export fails the tests, not a player.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 2 {
            return Err(format!("version {} (this server reads 2)", self.version));
        }
        if self.shapes != super::SLOTS {
            return Err(format!("{} shapes, the board has {}", self.shapes, super::SLOTS));
        }
        let names: Vec<&str> = Skill::ALL.iter().map(|s| s.name()).collect();
        if self.skills != names {
            return Err(format!("skills {:?}, the board has {names:?}", self.skills));
        }
        for (id, s) in &self.skins {
            if id.contains('@') || s.price < 0 {
                return Err(format!("skin {id}"));
            }
            if s.kind == Kind::Board && !s.skill.is_empty() {
                return Err(format!("board {id} has a skill"));
            }
            if !s.skill.is_empty() && s.skill().is_none() {
                return Err(format!("skin {id}: unknown skill {}", s.skill));
            }
            if !s.passive.is_empty() && (s.kind != Kind::Block || s.passive().is_none()) {
                return Err(format!("skin {id}: passive {} (block skins, known passives only)", s.passive));
            }
        }
        Tuning::new(self)?;
        let t = &self.trophies;
        if t.win < 0 || t.loss > 0 || t.win < t.draw || t.draw < t.loss {
            return Err(format!("trophies: win {}, draw {}, loss {} (win >= draw >= loss, win >= 0 >= loss)", t.win, t.draw, t.loss));
        }
        let bots = &t.bots;
        if bots.first().map(|b| b.at) != Some(0)
            || bots.windows(2).any(|w| w[0].at >= w[1].at)
            || bots.iter().any(|b| b.stage < 1 || b.stage as usize > self.stages.count)
        {
            return Err("trophies.bots: from 0 trophies, rising, stages 1..count".into());
        }
        if self.skin(&self.default_board).map(|s| s.kind) != Some(Kind::Board) {
            return Err(format!("default board {}", self.default_board));
        }
        for look in std::iter::once(&self.default_look).chain(&self.starter_skins) {
            if self.block(look).is_none() {
                return Err(format!("starter skin {look}"));
            }
        }
        let st = &self.stages;
        if st.rewards.len() != st.count || st.per_arena == 0 || st.count % st.per_arena != 0 {
            return Err("stages".into());
        }
        if !(0.0..=1.0).contains(&st.replay_share) || st.rewards.iter().any(|&r| r <= 0) {
            return Err("stage rewards".into());
        }
        let mut unlocked: Vec<&String> = self.unlocks.iter().flatten().collect();
        unlocked.sort();
        let mut all: Vec<&String> = self.skills.iter().collect();
        all.sort();
        if unlocked != all || self.unlocks.len() > st.count / st.per_arena + 1 {
            return Err("unlocks: every skill once, at most one step per arena".into());
        }
        let tiers = self.missions.iter().map(|m| m.targets.len()).max().unwrap_or(0);
        if self.mission_rewards.len() < tiers || self.mission_level.every <= 0 {
            return Err("mission rewards: one per tier".into());
        }
        for (i, r) in self.mission_rewards.iter().enumerate() {
            self.check_reward(r).map_err(|why| format!("mission tier {i}: {why}"))?;
        }
        self.check_reward(&self.mission_level.reward).map_err(|why| format!("mission level: {why}"))?;
        self.check_reward(&self.daily_bonus).map_err(|why| format!("daily bonus: {why}"))?;
        for m in &self.missions {
            if m.targets.is_empty() || m.targets.windows(2).any(|w| w[0] >= w[1]) {
                return Err(format!("mission {}: targets must rise", m.stat));
            }
            if !self.is_stat(&m.stat) {
                return Err(format!("mission {}: unknown stat", m.stat));
            }
        }
        if self.daily_count == 0 || self.daily_count > self.daily.iter().filter(|q| !q.stat.starts_with("skill_")).count() {
            return Err("daily_count: more than the quests every player can get".into());
        }
        for q in &self.daily {
            if !self.is_report_stat(&q.stat) {
                return Err(format!("daily quest {}: not a stat matches count", q.stat));
            }
            if q.target <= 0 {
                return Err(format!("daily quest {}", q.stat));
            }
            self.check_reward(&q.reward).map_err(|why| format!("daily quest {}: {why}", q.stat))?;
        }
        for (n, q) in self.main.iter().enumerate() {
            if q.target <= 0 || !self.is_stat(&q.stat) {
                return Err(format!("main quest {n}: target or stat {}", q.stat));
            }
            self.check_reward(&q.reward).map_err(|why| format!("main quest {n}: {why}"))?;
        }
        Ok(())
    }

    /// No negative amounts, and only real items.
    fn check_reward(&self, r: &Reward) -> Result<(), String> {
        if r.coins < 0 || r.gems < 0 {
            return Err("negative amount".into());
        }
        match r.skins.iter().find(|id| self.item(id).is_none()) {
            Some(bad) => Err(format!("unknown item {bad}")),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// content.json loads and passes `validate` (the server would refuse to start otherwise).
    #[test]
    fn loads() {
        let c = content();
        assert_eq!(c.skins.values().filter(|s| s.kind == Kind::Block).count(), 28, "Default + 9 skills x 3 looks");
        assert_eq!(c.default_owned().len(), 1 + 3 * 9);
    }

    #[test]
    fn trophies_never_go_below_zero() {
        use crate::sim::Outcome::*;
        let t = &content().trophies;
        assert_eq!((t.after(0, Win), t.after(100, Loss), t.after(100, Draw)), (30, 80, 100));
        assert_eq!((t.after(0, Loss), t.after(5, Loss), t.after(20, Loss)), (0, 0, 0), "floor 0");
    }

    #[test]
    fn the_bot_follows_trophies() {
        let t = &content().trophies;
        let stages: Vec<u32> = [0, 99, 100, 299, 300, 599, 600, 5000].iter().map(|&n| t.bot_stage(n)).collect();
        assert_eq!(stages, [5, 5, 10, 10, 20, 20, 30, 30]);
    }

    /// A few numbers checked against the game's rules (Campaign.reward, REPLAY_SHARE,
    /// SKINS, MAIN): a wrong export or a misread field shows up here.
    #[test]
    fn same_rules_as_the_game() {
        let c = content();
        assert_eq!(c.stages.count, 50);
        assert_eq!(c.stage_pay(0, true), 20, "(20 + 4 * 0)");
        assert_eq!(c.stage_pay(8, true), 52);
        assert_eq!(c.stage_pay(9, true), 168, "a champion pays triple: (20 + 36) * 3");
        assert_eq!(c.stage_pay(9, false), 33, "replays pay 20%, rounded down");
        let g = c.skin("glacier").unwrap();
        assert_eq!((g.kind, g.price, g.currency, g.passive(), g.skill()), (Kind::Block, 170, Currency::Coins, None, Some(Skill::Freeze)));
        let n = c.skin("nova").unwrap();
        assert_eq!((n.price, n.currency, n.passive()), (10, Currency::Gems, Some(Passive::Nova)));
        assert_eq!(c.skin("obsidian").map(|s| (s.kind, s.currency)), Some((Kind::Board, Currency::Gems)));
        assert_eq!(c.main[3].reward, Reward { skins: vec!["glacier@7".into()], ..Default::default() });
        assert_eq!(c.main[9].reward.gems, 20);
        assert_eq!((c.daily_bonus.coins, c.daily_bonus.gems, c.daily_count), (100, 10, 3));
        assert_eq!(c.daily[0].reward, Reward { coins: 100, ..Default::default() });
        assert_eq!((c.trophies.win, c.trophies.loss, c.trophies.draw), (30, -20, 0));
        assert_eq!((c.mission_rewards[5].coins, c.mission_rewards[5].gems), (500, 20));
        assert_eq!((c.mission_level.every, c.mission_level.reward.gems), (5, 20));
        assert_eq!(c.missions[0].targets, [5, 10, 20, 30, 40, 50]);
    }

    /// The skill and passive numbers are the ones the game's Board used as constants.
    #[test]
    fn tuning_has_the_games_numbers() {
        let t = super::super::board::tuning();
        assert_eq!((t.drill_blocks, t.shield_rows, t.quake_columns, t.rush_secs, t.freeze_secs), (4.0, 2.0, 3.0, 3.0, 1.5));
        assert_eq!((t.hook_rows, t.lift_rows, t.mirror_rows, t.bomb_radius), (1.0, 1.0, 1.0, 1.0));
        assert_eq!(t.set_tiers, vec![(9, 1.0), (6, 0.5), (3, 0.25)]);
        assert_eq!((t.passive_max, t.bastion_holes, t.reflection_rows, t.arcane_every, t.nova_size), (3, 1, 1, 4, 1));
        assert_eq!((t.gunmetal_score, t.magma_slow, t.redline_fast), (0.1, 0.05, 0.05));
        assert_eq!((t.vine_every, t.frostbite_every, t.frostbite_secs), (20.0, 10.0, 0.3));
    }

    /// Content naming a mechanic the board has no code for, or missing a number one needs,
    /// is refused.
    #[test]
    fn every_mechanic_needs_code_and_numbers() {
        let fresh = || -> Content { serde_json::from_str(include_str!("content.json")).unwrap() };
        assert!(fresh().validate().is_ok());
        let mut c = fresh();
        c.skill_params.get_mut("drill").unwrap().remove("blocks");
        assert!(c.validate().unwrap_err().contains("drill"), "a missing number");
        let mut c = fresh();
        c.passives.insert("laser".into(), Params::new());
        assert!(c.validate().unwrap_err().contains("laser"), "a passive without code");
        let mut c = fresh();
        c.passives.get_mut("nova").unwrap().insert("size".into(), 1.5);
        assert!(c.validate().is_err(), "a count must be whole");
        let mut c = fresh();
        c.daily[0].stat = "beaten".into();
        assert!(c.validate().unwrap_err().contains("daily quest beaten"), "a daily quest must follow a match stat");
        let mut c = fresh();
        c.main[0].stat = "jumps".into();
        assert!(c.validate().unwrap_err().contains("jumps"), "an unknown stat");
        let mut c = fresh();
        c.skins.get_mut("glacier").unwrap().passive = "laser".into();
        assert!(c.validate().unwrap_err().contains("glacier"), "a skin naming an unknown passive");
    }

    #[test]
    fn items() {
        let c = content();
        assert_eq!(c.item("glacier@7").map(|(s, p)| (s.price, p)), Some((170, Some(7))));
        assert_eq!(c.item("midnight").map(|(s, p)| (s.price, p)), Some((300, None)));
        for bad in ["glacier", "glacier@9", "glacier@-1", "glacier@07", "glacier@+7", "midnight@0", "laser@1", "", "@1"] {
            assert!(c.item(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn unlocks() {
        let c = content();
        assert_eq!(c.unlocked_skills(0), ["drill", "freeze"]);
        assert_eq!(c.unlocked_skills(9), ["drill", "freeze"], "the champion not beaten yet");
        assert_eq!(c.unlocked_skills(10), ["drill", "shield", "quake", "freeze"]);
        assert_eq!(c.unlocked_skills(50).len(), 9);
        assert_eq!(c.unlock_step("mirror"), 4);
    }
}
