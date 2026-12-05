//! The game's progress rules: skins and prices, stage rewards, unlocks, missions, daily and
//! main quests. Written by the game's export_content.gd (from `Campaign` and `Board`) into
//! content.json, so prices and rewards are never typed twice; the game's tests fail when
//! this copy is out of date. Only the numbers live here: texts and colors stay in the game.

use std::{collections::BTreeMap, sync::OnceLock};

use serde::Deserialize;

use super::board::Skill;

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
    /// A gem skin, with a passive.
    pub gem: bool,
}

impl Skin {
    pub fn skill(&self) -> Option<Skill> {
        Skill::from_name(&self.skill)
    }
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

#[derive(Debug, Deserialize)]
pub struct Mission {
    pub stat: String,
    /// One per tier, rising.
    pub targets: Vec<i64>,
}

#[derive(Debug, Deserialize)]
pub struct Daily {
    pub stat: String,
    pub target: i64,
    pub coins: i64,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
pub struct Reward {
    #[serde(default)]
    pub coins: i64,
    #[serde(default)]
    pub gems: i64,
    /// Block items "look@shape", or board ids. One already owned pays its price instead.
    #[serde(default)]
    pub skins: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Main {
    pub stat: String,
    pub target: i64,
    pub reward: Reward,
}

#[derive(Debug, Deserialize)]
pub struct DailyBonus {
    pub coins: i64,
    pub gems: i64,
}

#[derive(Debug, Deserialize)]
pub struct Content {
    pub version: u32,
    pub shapes: usize,
    /// `Board.SKILLS` order.
    pub skills: Vec<String>,
    pub skins: BTreeMap<String, Skin>,
    pub default_board: String,
    pub default_look: String,
    pub starter_skins: Vec<String>,
    pub allow_duplicate_skins: bool,
    pub stages: Stages,
    /// Skills unlocked from the start, then after each arena's champion in turn.
    pub unlocks: Vec<Vec<String>>,
    pub missions: Vec<Mission>,
    /// Claiming tier t pays mission_coins[t] and mission_gems[t].
    pub mission_coins: Vec<i64>,
    pub mission_gems: Vec<i64>,
    /// Every this many mission claims is a new level, worth level_gems more.
    pub missions_per_level: i64,
    pub level_gems: i64,
    /// The pool daily quests are picked from, daily_count a day.
    pub daily: Vec<Daily>,
    pub daily_count: usize,
    /// For finishing all of a day's quests.
    pub daily_bonus: DailyBonus,
    /// The main quests, done in order.
    pub main: Vec<Main>,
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

    /// Checks what the server relies on, so a bad export fails the tests, not a player.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!("version {} (this server reads 1)", self.version));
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
            if s.gem != (s.currency == Currency::Gems) {
                return Err(format!("skin {id}: gem skins are the ones sold for gems"));
            }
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
        if self.mission_coins.len() < tiers || self.mission_gems.len() < tiers || self.missions_per_level <= 0 {
            return Err("mission rewards: one per tier".into());
        }
        for m in &self.missions {
            if m.targets.is_empty() || m.targets.windows(2).any(|w| w[0] >= w[1]) {
                return Err(format!("mission {}: targets must rise", m.stat));
            }
        }
        if self.daily_count == 0 || self.daily_count > self.daily.iter().filter(|q| !q.stat.starts_with("skill_")).count() {
            return Err("daily_count: more than the quests every player can get".into());
        }
        for q in &self.daily {
            if let Some(skill) = q.stat.strip_prefix("skill_") {
                if Skill::from_name(skill).is_none() {
                    return Err(format!("daily quest {}: unknown skill", q.stat));
                }
            }
            if q.target <= 0 || q.coins < 0 {
                return Err(format!("daily quest {}", q.stat));
            }
        }
        for (n, q) in self.main.iter().enumerate() {
            if q.target <= 0 || q.reward.coins < 0 || q.reward.gems < 0 {
                return Err(format!("main quest {n}"));
            }
            if let Some(bad) = q.reward.skins.iter().find(|id| self.item(id).is_none()) {
                return Err(format!("main quest {n}: unknown item {bad}"));
            }
        }
        Ok(())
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
        assert_eq!((g.kind, g.price, g.currency, g.gem, g.skill()), (Kind::Block, 170, Currency::Coins, false, Some(Skill::Freeze)));
        let n = c.skin("nova").unwrap();
        assert_eq!((n.price, n.currency, n.gem), (10, Currency::Gems, true));
        assert_eq!(c.skin("obsidian").map(|s| (s.kind, s.currency)), Some((Kind::Board, Currency::Gems)));
        assert_eq!(c.main[3].reward, Reward { skins: vec!["glacier@7".into()], ..Default::default() });
        assert_eq!(c.main[9].reward.gems, 20);
        assert_eq!((c.daily_bonus.coins, c.daily_bonus.gems, c.daily_count), (100, 10, 3));
        assert_eq!(c.missions[0].targets, [5, 10, 20, 30, 40, 50]);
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
