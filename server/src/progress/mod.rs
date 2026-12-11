//! Game progress of a signed-in player, by the server's rules (content.json): campaign
//! reports, quest and mission claims, the shop and the deck. Pure logic on a `Profile` in
//! memory; routes.rs loads it from the database, applies one request and saves it in one
//! transaction. Mirrors the game's `Campaign`, which keeps the same rules for players
//! without an account.

pub mod reason;
pub mod routes;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::api::ApiError;
pub use reason::Reason;
use crate::sim::{
    content::{Content, Currency, Goal, Kind, Reward},
    content,
    rng::SplitMix64,
    Deck, SLOTS,
};

/// Deck presets a player keeps; the active one is played (sent in join_queue).
pub const PRESETS: usize = 3;

/// Limits for campaign reports, which the phone sends and the server can't replay. They
/// are generous on purpose: they stop impossible numbers, not good players.
pub mod limits {
    /// Longest match a report may claim, in seconds.
    pub const MAX_SECONDS: f64 = 7200.0;
    /// Pieces per second no player keeps up for a whole match.
    pub const PIECES_PER_SEC: f64 = 8.0;
    /// Reports in one sync request.
    pub const REPORTS_PER_SYNC: usize = 100;
    /// An uploaded stat is at most this (keeps the sums far from overflowing).
    pub const IMPORT_STAT_MAX: i64 = 1_000_000_000;
    /// Days of daily quests an upload is credited with: one per this many matches played...
    pub const IMPORT_MATCHES_PER_DAY: i64 = 3;
    /// ...and at most this many.
    pub const IMPORT_DAYS_MAX: i64 = 90;
    /// Stage replays (wins beyond `beaten`) an upload is credited with, at most.
    pub const IMPORT_REPLAYS_MAX: i64 = 100;
}

/// The phone's local progress (campaign.cfg), as the game uploads it once at the first
/// sign-in to an empty account. Every number is checked and clamped: see `Profile::import`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Import {
    pub coins: i64,
    pub gems: i64,
    pub beaten: i64,
    pub main_claimed: i64,
    pub mission_tiers: BTreeMap<String, i64>,
    pub stats: BTreeMap<String, i64>,
    /// Items collected; starter skins may be listed too (they are left out).
    pub owned: Vec<String>,
    /// The active preset (older games send only this).
    pub deck: Vec<String>,
    /// All presets (newer games); missing or the wrong count: every preset is `deck`.
    pub decks: Vec<Vec<String>>,
    pub active_deck: usize,
    pub board: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DailyQuest {
    /// Index into content.daily.
    pub i: usize,
    pub progress: i64,
    pub claimed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub coins: i64,
    pub gems: i64,
    /// Stages beaten; stages unlock in order, so also the next one to play.
    pub beaten: usize,
    /// Main quests claimed; also the index of the open one.
    pub main_claimed: usize,
    /// Mission stat -> tiers claimed.
    pub mission_tiers: BTreeMap<String, usize>,
    /// Lifetime counters: played, won, lines, sent, quads, skills, skill_<name>,
    /// best_score, online_played.
    pub stats: BTreeMap<String, i64>,
    /// Deck presets, `PRESETS` of them, a look id per shape each.
    pub decks: Vec<Vec<String>>,
    /// The preset played and edited, an index into `decks`.
    pub active_deck: usize,
    pub board: String,
    /// The UTC day `daily` was picked for, "2026-12-05".
    pub daily_date: Option<String>,
    pub daily: Vec<DailyQuest>,
    pub daily_bonus: bool,
    /// Items collected (bought, won, uploaded); the starter skins aren't listed.
    pub owned: Vec<String>,
    /// The phone's local progress was uploaded (once).
    pub imported: bool,
    /// From online matches only (`routes::record_online_match`); never below 0. Requests
    /// here only read it, so their saves leave it alone.
    pub trophies: i64,
}

/// One coin/gem change, as it goes into the ledger.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub reason: String,
    pub coins: i64,
    pub gems: i64,
    pub coins_after: i64,
    pub gems_after: i64,
}

/// What one request changed besides the profile row: ledger rows and new items.
#[derive(Debug, Default)]
pub struct Changes {
    pub ledger: Vec<Entry>,
    /// (item, source): source is buy, reward or import.
    pub items: Vec<(String, &'static str)>,
}

/// What a request paid the player, for the game to show.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Paid {
    pub coins: i64,
    pub gems: i64,
    pub skins: Vec<String>,
}

impl Changes {
    pub fn paid(&self) -> Paid {
        Paid {
            coins: self.ledger.iter().map(|e| e.coins).filter(|&c| c > 0).sum(),
            gems: self.ledger.iter().map(|e| e.gems).filter(|&g| g > 0).sum(),
            skins: self.items.iter().filter(|(_, s)| *s == "reward").map(|(i, _)| i.clone()).collect(),
        }
    }
}

/// A finished campaign match, as the phone reports it.
#[derive(Clone, Debug, Deserialize)]
pub struct Report {
    /// A random UUID the phone gives the report, so sending it twice counts once.
    pub id: String,
    /// 0-based stage index.
    pub stage: usize,
    pub won: bool,
    pub score: i64,
    pub lines: i64,
    pub sent: i64,
    pub quads: i64,
    /// Skill name -> times fired (Board.skills_used).
    #[serde(default)]
    pub skills: BTreeMap<String, i64>,
    pub seconds: f64,
}

impl Report {
    pub fn skills_total(&self) -> i64 {
        self.skills.values().sum()
    }
}

/// What one finished match adds to each stat, for every place that counts them: lifetime
/// stats and today's quests (later events too). Most stats add up; best_score keeps the best.
pub struct Tally {
    add: BTreeMap<String, i64>,
    best_score: i64,
}

impl Tally {
    pub fn of(r: &Report) -> Tally {
        let mut add: BTreeMap<String, i64> = [
            ("played", 1),
            ("won", r.won as i64),
            ("lines", r.lines),
            ("sent", r.sent),
            ("quads", r.quads),
            ("skills", r.skills_total()),
        ]
        .into_iter()
        .map(|(k, n)| (k.to_string(), n))
        .collect();
        add.extend(r.skills.iter().map(|(k, &n)| (format!("skill_{k}"), n)));
        Tally { add, best_score: r.score }
    }

    /// Progress `old` in `stat` with this match counted.
    pub fn count(&self, stat: &str, old: i64) -> i64 {
        if stat == "best_score" {
            old.max(self.best_score)
        } else {
            old + self.add.get(stat).copied().unwrap_or(0)
        }
    }

    /// The stats this match counts in.
    pub fn stats(&self) -> impl Iterator<Item = &str> {
        self.add.keys().map(String::as_str).chain(std::iter::once("best_score"))
    }
}

fn refuse(status: StatusCode, code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(status, code, message)
}

fn conflict(message: impl Into<String>) -> ApiError {
    refuse(StatusCode::CONFLICT, "already_claimed", message)
}

/// Days since 1970-01-01 (UTC) at unix time `secs`: daily quests change at midnight UTC.
pub fn utc_day(secs: i64) -> i64 {
    secs.div_euclid(86_400)
}

pub fn today() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    utc_day(secs)
}

/// "2026-12-05" for a day number (days since 1970-01-01), by the proleptic Gregorian
/// calendar (Howard Hinnant's civil_from_days).
pub fn date_string(day: i64) -> String {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Today's quests for a player who has beaten `beaten` stages: content.daily_count picked
/// from the pool by SplitMix64 seeded with the day number, leaving out quests for skills
/// that can't fire yet. Every player with the same unlocks gets the same quests that day.
pub fn pick_daily(c: &Content, day: i64, beaten: usize) -> Vec<usize> {
    let skills = c.unlocked_skills(beaten);
    let mut pool: Vec<usize> = (0..c.daily.len())
        .filter(|&i| c.daily[i].stat.strip_prefix("skill_").is_none_or(|s| skills.contains(&s)))
        .collect();
    let mut rng = SplitMix64::new(day as u64);
    (0..c.daily_count).map(|_| pool.remove(rng.below(pool.len() as i32) as usize)).collect()
}

impl Default for Profile {
    fn default() -> Self {
        Profile::new()
    }
}

impl Profile {
    /// A new player's profile: nothing earned, every shape in the Default skin.
    pub fn new() -> Profile {
        let c = content();
        Profile {
            coins: 0,
            gems: 0,
            beaten: 0,
            main_claimed: 0,
            mission_tiers: BTreeMap::new(),
            stats: BTreeMap::new(),
            decks: vec![vec![c.default_look.clone(); SLOTS]; PRESETS],
            active_deck: 0,
            board: c.default_board.clone(),
            daily_date: None,
            daily: Vec::new(),
            daily_bonus: false,
            owned: Vec::new(),
            imported: false,
            trophies: 0,
        }
    }

    /// The presets as stored: `decks` (the `decks` column) when it holds `PRESETS` decks of
    /// `SLOTS` looks, else every preset is `deck` (a profile from before presets), else all
    /// Default (a new profile's `[]`). A bad `active` goes back to 0.
    pub fn stored_decks(deck: Vec<String>, decks: Vec<Vec<String>>, active: usize) -> (Vec<Vec<String>>, usize) {
        if decks.len() == PRESETS && decks.iter().all(|d| d.len() == SLOTS) {
            return (decks, if active < PRESETS { active } else { 0 });
        }
        let one = if deck.len() == SLOTS { deck } else { Profile::new().deck().to_vec() };
        (vec![one; PRESETS], 0)
    }

    /// The active preset: the deck played.
    pub fn deck(&self) -> &[String] {
        &self.decks[self.active_deck]
    }

    /// Owns board `id` or block item `look@shape`: a starter, or collected.
    pub fn owns(&self, id: &str) -> bool {
        content().default_owned().iter().any(|o| o == id) || self.owned.iter().any(|o| o == id)
    }

    /// A free item, not counted as collected: a starter, or a shape's own basic skin
    /// ("shield@1"), which old saves list (the game's `Campaign._free`).
    fn free(id: &str) -> bool {
        let c = content();
        if c.default_owned().iter().any(|o| o == id) {
            return true;
        }
        id.split_once('@')
            .is_some_and(|(look, p)| c.skills.iter().position(|s| s == look).map(|i| i.to_string()) == Some(p.to_string()))
    }

    /// A stat the way the game counts it (`Campaign.stat`).
    pub fn stat(&self, name: &str) -> i64 {
        let c = content();
        match name {
            "beaten" => self.beaten as i64,
            "owned" => self.owned.iter().filter(|id| !Self::free(id)).count() as i64,
            "deck_skills" => self.deck().iter().filter(|l| c.block(l).is_some_and(|s| !s.skill.is_empty())).count() as i64,
            _ => self.stats.get(name).copied().unwrap_or(0),
        }
    }

    /// Picks today's quests when the UTC day changed since they were picked.
    pub fn refresh_daily(&mut self, day: i64) {
        let date = date_string(day);
        if self.daily_date.as_deref() == Some(date.as_str()) {
            return;
        }
        self.daily = pick_daily(content(), day, self.beaten)
            .into_iter()
            .map(|i| DailyQuest { i, progress: 0, claimed: false })
            .collect();
        self.daily_date = Some(date);
        self.daily_bonus = false;
    }

    /// Adds coins and gems (negative to spend) with a ledger row. The reason must be new
    /// for this player: the database refuses a reason twice.
    fn pay(&mut self, ch: &mut Changes, reason: Reason, coins: i64, gems: i64) {
        if coins == 0 && gems == 0 {
            return;
        }
        self.coins += coins;
        self.gems += gems;
        ch.ledger.push(Entry { reason: reason.to_string(), coins, gems, coins_after: self.coins, gems_after: self.gems });
    }

    /// Pays a reward: coins, gems and skins; a skin already owned pays its price instead.
    fn grant(&mut self, ch: &mut Changes, reason: Reason, r: &Reward) {
        let c = content();
        let (mut coins, mut gems) = (r.coins, r.gems);
        for id in &r.skins {
            if !self.owns(id) {
                self.owned.push(id.clone());
                ch.items.push((id.clone(), "reward"));
                continue;
            }
            let (skin, _) = c.item(id).expect("content.json checks reward items");
            match skin.currency {
                Currency::Coins => coins += skin.price,
                Currency::Gems => gems += skin.price,
            }
        }
        self.pay(ch, reason, coins, gems);
    }

    /// Pays `goal` once `progress` reached its target, with `extra` in the same ledger row
    /// (a mission tier that is also a new mission level). `what` names it for the player.
    fn claim_goal(
        &mut self,
        ch: &mut Changes,
        reason: Reason,
        goal: &Goal,
        progress: i64,
        extra: Option<&Reward>,
        what: &str,
    ) -> Result<(), ApiError> {
        if progress < goal.target {
            return Err(refuse(StatusCode::FORBIDDEN, "not_ready", format!("This {what} isn't done yet")));
        }
        let reward = match extra {
            Some(e) => goal.reward.plus(e),
            None => goal.reward.clone(),
        };
        self.grant(ch, reason, &reward);
        Ok(())
    }

    /// Checks a report against what a match can do; the reason when it can't be real.
    pub fn check_report(&self, r: &Report) -> Result<(), String> {
        let c = content();
        if uuid::Uuid::parse_str(&r.id).is_err() {
            return Err("report id isn't a UUID".into());
        }
        if r.stage >= c.stages.count {
            return Err(format!("no stage {}", r.stage + 1));
        }
        if r.stage > self.beaten {
            return Err(format!("stage {} isn't open yet", r.stage + 1));
        }
        if !(r.seconds > 0.0 && r.seconds <= limits::MAX_SECONDS) {
            return Err("match length".into());
        }
        if [r.score, r.lines, r.sent, r.quads].iter().any(|&n| n < 0) {
            return Err("negative numbers".into());
        }
        let unlocked = c.unlocked_skills(self.beaten);
        for (name, &n) in &r.skills {
            if n < 0 || !unlocked.contains(&name.as_str()) {
                return Err(format!("skill {name}"));
            }
        }
        // Each piece is at most 4 cells and fires its skill at most once. Junk rows and
        // skills that clear cells let lines pass the cells placed, so the cap is loose.
        let pieces = (r.seconds * limits::PIECES_PER_SEC).ceil() as i64 + 10;
        let skills = r.skills_total();
        let max_level = r.lines / 8 + 1;
        let checks = [
            (r.lines <= pieces, "lines"),
            (r.quads * 4 <= r.lines, "quads"),
            (skills <= pieces, "skills"),
            (r.sent <= 4 * r.lines + 4 * skills + 10, "junk sent"),
            // A line scores at most 800/4 x (level + 1) x 1.9 (Gunmetal on every shape);
            // a hard drop at most 2 per row.
            (r.score <= 380 * r.lines * max_level + 40 * pieces, "score"),
        ];
        match checks.iter().find(|(ok, _)| !ok) {
            Some((_, what)) => Err(format!("too many {what} for the match length")),
            None => Ok(()),
        }
    }

    /// Applies a checked report: stats, today's quests, and the stage win's coins (full on
    /// the first win, a share on replays). Returns the coins paid. `refresh_daily` first.
    pub fn apply_report(&mut self, ch: &mut Changes, r: &Report) -> Result<i64, String> {
        self.check_report(r)?;
        let tally = Tally::of(r);
        for stat in tally.stats() {
            let old = self.stats.get(stat).copied().unwrap_or(0);
            self.stats.insert(stat.to_string(), tally.count(stat, old));
        }
        let c = content();
        for q in &mut self.daily {
            q.progress = tally.count(&c.daily[q.i].stat, q.progress);
        }
        if !r.won {
            return Ok(0);
        }
        let first = r.stage == self.beaten;
        let pay = c.stage_pay(r.stage, first);
        let reason = if first { Reason::Stage(r.stage) } else { Reason::Replay { stage: r.stage, report: r.id.clone() } };
        if first {
            self.beaten += 1;
        }
        self.pay(ch, reason, pay, 0);
        Ok(pay)
    }

    /// Claims main quest `n`, the open one.
    pub fn claim_main(&mut self, ch: &mut Changes, n: usize) -> Result<(), ApiError> {
        let c = content();
        if n < self.main_claimed {
            return Err(conflict("Already claimed"));
        }
        let Some(q) = c.main.get(n).filter(|_| n == self.main_claimed) else {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid", "This quest isn't open"));
        };
        self.claim_goal(ch, Reason::Main(n), q, self.stat(&q.stat), None, "quest")?;
        self.main_claimed += 1;
        Ok(())
    }

    /// Claims today's quest in `slot`.
    pub fn claim_daily(&mut self, ch: &mut Changes, slot: usize) -> Result<(), ApiError> {
        let c = content();
        let Some(q) = self.daily.get(slot) else {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid", "No such quest"));
        };
        if q.claimed {
            return Err(conflict("Already claimed"));
        }
        let date = self.daily_date.clone().unwrap_or_default();
        self.claim_goal(ch, Reason::Daily { date, slot }, &c.daily[q.i], q.progress, None, "quest")?;
        self.daily[slot].claimed = true;
        Ok(())
    }

    /// Claims the bonus for finishing all of today's quests.
    pub fn claim_daily_bonus(&mut self, ch: &mut Changes) -> Result<(), ApiError> {
        if self.daily_bonus {
            return Err(conflict("Already claimed"));
        }
        if self.daily.is_empty() || !self.daily.iter().all(|q| q.claimed) {
            return Err(refuse(StatusCode::FORBIDDEN, "not_ready", "Claim all of today's quests first"));
        }
        self.daily_bonus = true;
        let date = self.daily_date.clone().unwrap_or_default();
        self.grant(ch, Reason::DailyBonus { date }, &content().daily_bonus);
        Ok(())
    }

    /// Claims tier `tier` (0-based) of the mission for `stat`, the next one. Every
    /// mission_level.every claims also pays the level's reward, in the same ledger row.
    pub fn claim_mission(&mut self, ch: &mut Changes, stat: &str, tier: usize) -> Result<(), ApiError> {
        let c = content();
        let Some(m) = c.missions.iter().find(|m| m.stat == stat) else {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid", "No such mission"));
        };
        let done = self.mission_tiers.get(stat).copied().unwrap_or(0);
        if tier < done {
            return Err(conflict("Already claimed"));
        }
        let Some(goal) = c.mission_goal(m, tier).filter(|_| tier == done) else {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid", "This mission tier isn't open"));
        };
        // This claim is a new mission level when the claims so far, with it, make one.
        let claimed = self.mission_tiers.values().sum::<usize>() + 1;
        let level = (claimed as i64 % c.mission_level.every == 0).then_some(&c.mission_level.reward);
        let reason = Reason::Mission { stat: stat.to_string(), tier };
        self.claim_goal(ch, reason, &goal, self.stat(stat), level, "mission")?;
        self.mission_tiers.insert(stat.to_string(), tier + 1);
        Ok(())
    }

    /// Buys board `id` or block item `look@shape`: owned, unlocked and affordable checked.
    pub fn buy(&mut self, ch: &mut Changes, item: &str) -> Result<(), ApiError> {
        let c = content();
        let Some((skin, _)) = c.item(item) else {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid", "No such item"));
        };
        if self.owns(item) {
            return Err(refuse(StatusCode::CONFLICT, "owned", "You already own this"));
        }
        if skin.kind == Kind::Block && !skin.skill.is_empty() && !c.unlocked_skills(self.beaten).contains(&skin.skill.as_str()) {
            return Err(refuse(StatusCode::FORBIDDEN, "locked", "Beat the next champion to unlock this skill"));
        }
        let (have, name) = match skin.currency {
            Currency::Coins => (self.coins, "coins"),
            Currency::Gems => (self.gems, "gems"),
        };
        if have < skin.price {
            return Err(refuse(StatusCode::FORBIDDEN, "not_enough", format!("Not enough {name}")));
        }
        let (coins, gems) = match skin.currency {
            Currency::Coins => (-skin.price, 0),
            Currency::Gems => (0, -skin.price),
        };
        self.pay(ch, Reason::Buy(item.to_string()), coins, gems);
        self.owned.push(item.to_string());
        ch.items.push((item.to_string(), "buy"));
        Ok(())
    }

    /// Sets the active preset (a look per shape) and the board: real skins, owned.
    pub fn set_deck(&mut self, skins: &[String], board: &str) -> Result<(), ApiError> {
        let c = content();
        Deck::check(skins).map_err(|why| refuse(StatusCode::BAD_REQUEST, "bad_deck", why))?;
        for (p, look) in skins.iter().enumerate() {
            if *look != c.default_look && !self.owns(&format!("{look}@{p}")) {
                return Err(refuse(StatusCode::FORBIDDEN, "not_owned", "Your deck has a skin you don't own"));
            }
        }
        if c.skin(board).map(|s| s.kind) != Some(Kind::Board) || !self.owns(board) {
            return Err(refuse(StatusCode::FORBIDDEN, "not_owned", "You don't own this board"));
        }
        self.decks[self.active_deck] = skins.to_vec();
        self.board = board.to_string();
        Ok(())
    }

    /// Makes preset `n` the one played and edited.
    pub fn select_deck(&mut self, n: usize) -> Result<(), ApiError> {
        if n >= PRESETS {
            return Err(refuse(StatusCode::BAD_REQUEST, "bad_deck", format!("There are {PRESETS} decks")));
        }
        self.active_deck = n;
        Ok(())
    }

    /// Nothing earned yet, so the phone's local progress may be uploaded (once). Online
    /// matches (`online_played`) and deck changes with starter skins don't count. Any ledger
    /// row or applied report leaves a mark here too (coins, an item, a claim or `played`),
    /// so the database needn't be asked.
    pub fn importable(&self) -> bool {
        !self.imported
            && self.coins == 0
            && self.gems == 0
            && self.beaten == 0
            && self.main_claimed == 0
            && self.mission_tiers.values().all(|&t| t == 0)
            && self.owned.is_empty()
            && self.stats.iter().all(|(k, &v)| k == "online_played" || v == 0)
    }

    /// Takes the phone's local progress into this empty profile, once, clamping what
    /// couldn't have been earned: beaten <= stages; stats >= 0 (won >= beaten and
    /// played >= won are raised); items real, and their skill unlocked unless a main quest
    /// gives them; quests and mission tiers only while their targets are met; coins and
    /// gems at most what the stages, quests and missions shown could have paid, plus some
    /// daily quests and replays, minus what the items owned cost (items that don't fit are
    /// dropped from the end). Pays the coins and gems as one "import" ledger row.
    /// Returns the fields that were clamped. `day` picks today's quests again for the new
    /// unlocks.
    pub fn import(&mut self, ch: &mut Changes, im: &Import, day: i64) -> Result<Vec<&'static str>, ApiError> {
        let c = content();
        if self.imported {
            return Err(refuse(StatusCode::CONFLICT, "already_imported", "This account already took a phone's progress"));
        }
        if !self.importable() {
            return Err(refuse(StatusCode::CONFLICT, "not_empty", "This account already has progress"));
        }
        let mut clamped = Vec::new();
        let mut note = |changed: bool, field: &'static str| {
            if changed && !clamped.contains(&field) {
                clamped.push(field);
            }
        };

        self.beaten = im.beaten.clamp(0, c.stages.count as i64) as usize;
        note(self.beaten as i64 != im.beaten, "beaten");

        let unlocked = c.unlocked_skills(self.beaten);
        let mut stats = BTreeMap::new();
        for (k, &v) in &im.stats {
            let known = ["played", "won", "lines", "sent", "quads", "skills", "best_score", "online_played"].contains(&k.as_str())
                || k.strip_prefix("skill_").is_some_and(|s| c.skills.iter().any(|n| n == s));
            if known {
                stats.insert(k.clone(), v.clamp(0, limits::IMPORT_STAT_MAX));
            }
        }
        let online = self.stat("online_played").max(stats.get("online_played").copied().unwrap_or(0));
        let won = stats.get("won").copied().unwrap_or(0).max(self.beaten as i64);
        stats.insert("won".into(), won);
        let played = stats.get("played").copied().unwrap_or(0).max(won);
        stats.insert("played".into(), played);
        if online > 0 {
            stats.insert("online_played".into(), online);
        }
        stats.retain(|_, v| *v > 0);
        let mut given: BTreeMap<String, i64> = im.stats.iter().filter(|(_, &v)| v != 0).map(|(k, &v)| (k.clone(), v)).collect();
        if online > 0 {
            given.insert("online_played".into(), online);
        }
        note(stats != given, "stats");
        self.stats = stats;

        // Items: real, not free, once each; a skill skin only once its skill is unlocked,
        // unless a main quest gives it.
        let quest_skins: Vec<&String> = c.main.iter().flat_map(|q| &q.reward.skins).collect();
        let mut owned: Vec<String> = Vec::new();
        for id in &im.owned {
            let Some((skin, _)) = c.item(id) else { continue };
            let open = skin.skill.is_empty() || unlocked.contains(&skin.skill.as_str()) || quest_skins.contains(&id);
            if !Self::free(id) && open && !owned.contains(id) {
                owned.push(id.clone());
            }
        }
        let wanted = im.owned.iter().filter(|id| !Self::free(id)).count();
        self.owned = owned;
        note(self.owned.len() != wanted, "owned");

        // Quests, missions, the deck and the balance depend on each other through the items
        // owned (the "owned" mission, "deck_skills"): repeat until no item is dropped.
        let (coins, gems) = loop {
            self.import_deck(im, &mut note);
            self.main_claimed = 0;
            while self.main_claimed < (im.main_claimed.max(0) as usize).min(c.main.len()) {
                let q = &c.main[self.main_claimed];
                if self.stat(&q.stat) < q.target {
                    break;
                }
                self.main_claimed += 1;
            }
            self.mission_tiers.clear();
            for m in &c.missions {
                let want = im.mission_tiers.get(&m.stat).copied().unwrap_or(0).clamp(0, m.targets.len() as i64) as usize;
                let met = m.targets.iter().take_while(|&&t| self.stat(&m.stat) >= t).count();
                if want.min(met) > 0 {
                    self.mission_tiers.insert(m.stat.clone(), want.min(met));
                }
            }
            let (earned_c, earned_g) = self.could_have_earned();
            let reward_skins: Vec<&String> = c.main[..self.main_claimed].iter().flat_map(|q| &q.reward.skins).collect();
            let cost = |cur: Currency, owned: &[String]| -> i64 {
                owned
                    .iter()
                    .filter(|id| !reward_skins.contains(id))
                    .filter_map(|id| c.item(id))
                    .filter(|(s, _)| s.currency == cur)
                    .map(|(s, _)| s.price)
                    .sum()
            };
            let (spent_c, spent_g) = (cost(Currency::Coins, &self.owned), cost(Currency::Gems, &self.owned));
            let over = if spent_c > earned_c {
                Some(Currency::Coins)
            } else if spent_g > earned_g {
                Some(Currency::Gems)
            } else {
                None
            };
            let Some(cur) = over else { break (earned_c - spent_c, earned_g - spent_g) };
            let last = self
                .owned
                .iter()
                .rposition(|id| !reward_skins.contains(&id) && c.item(id).is_some_and(|(s, _)| s.currency == cur))
                .expect("something costs that currency");
            self.owned.remove(last);
            note(true, "owned");
        };
        note(self.main_claimed as i64 != im.main_claimed.max(0), "main_claimed");
        let tiers: BTreeMap<String, i64> = im.mission_tiers.iter().filter(|(_, &t)| t != 0).map(|(k, &t)| (k.clone(), t)).collect();
        note(self.mission_tiers.iter().map(|(k, &t)| (k.clone(), t as i64)).collect::<BTreeMap<_, _>>() != tiers, "mission_tiers");
        let (pay_c, pay_g) = (im.coins.clamp(0, coins), im.gems.clamp(0, gems));
        note(pay_c != im.coins, "coins");
        note(pay_g != im.gems, "gems");

        self.pay(ch, Reason::Import, pay_c, pay_g);
        ch.items.extend(self.owned.iter().map(|id| (id.clone(), "import")));
        self.imported = true;
        self.daily_date = None; // today's quests for the new unlocks
        self.refresh_daily(day);
        Ok(clamped)
    }

    /// The uploaded presets and board, where owned; Default (and the free board) elsewhere.
    /// An older game sends one deck: every preset gets it.
    fn import_deck(&mut self, im: &Import, note: &mut impl FnMut(bool, &'static str)) {
        let c = content();
        let fresh = Profile::new();
        let given = if im.decks.len() == PRESETS { im.decks.clone() } else { vec![im.deck.clone(); PRESETS] };
        self.decks = given
            .iter()
            .map(|d| {
                if d.len() == SLOTS && Deck::check(d).is_ok() {
                    d.iter()
                        .enumerate()
                        .map(|(p, look)| if *look == c.default_look || self.owns(&format!("{look}@{p}")) { look.clone() } else { c.default_look.clone() })
                        .collect()
                } else {
                    fresh.deck().to_vec()
                }
            })
            .collect();
        self.active_deck = if im.decks.len() == PRESETS { im.active_deck.min(PRESETS - 1) } else { 0 };
        note(self.decks != given || self.active_deck != im.active_deck, "deck");
        let board_ok = c.skin(&im.board).map(|s| s.kind) == Some(Kind::Board) && self.owns(&im.board);
        self.board = if board_ok { im.board.clone() } else { fresh.board };
        note(self.board != im.board, "board");
    }

    /// The most coins and gems the progress in this profile could have paid: stage first
    /// wins, main quests and mission tiers claimed (a main quest's skin counts as its
    /// price when it isn't owned), plus up to limits::IMPORT_DAYS_MAX days of daily quests
    /// (one day per IMPORT_MATCHES_PER_DAY matches played) and IMPORT_REPLAYS_MAX replays.
    fn could_have_earned(&self) -> (i64, i64) {
        let c = content();
        let mut coins: i64 = c.stages.rewards[..self.beaten].iter().sum();
        let mut gems = 0;
        let mut add = |(c, g): (i64, i64), times: i64| {
            coins += c * times;
            gems += g * times;
        };
        for q in &c.main[..self.main_claimed] {
            add(self.worth(&q.reward), 1);
        }
        let mut claims = 0;
        for &tiers in self.mission_tiers.values() {
            for r in &c.mission_rewards[..tiers] {
                add(self.worth(r), 1);
            }
            claims += tiers as i64;
        }
        add(self.worth(&c.mission_level.reward), claims / c.mission_level.every);
        let days = (self.stat("played") / limits::IMPORT_MATCHES_PER_DAY).min(limits::IMPORT_DAYS_MAX);
        // A day's best: the quests paying the most coins, and (maybe others) the most gems.
        let daily: Vec<(i64, i64)> = c.daily.iter().map(|d| self.worth(&d.reward)).collect();
        let mut best_c: Vec<i64> = daily.iter().map(|w| w.0).collect();
        let mut best_g: Vec<i64> = daily.iter().map(|w| w.1).collect();
        best_c.sort_unstable_by(|a, b| b.cmp(a));
        best_g.sort_unstable_by(|a, b| b.cmp(a));
        let day = (best_c.iter().take(c.daily_count).sum::<i64>(), best_g.iter().take(c.daily_count).sum::<i64>());
        add(day, days);
        add(self.worth(&c.daily_bonus), days);
        let replays = (self.stat("won") - self.beaten as i64).clamp(0, limits::IMPORT_REPLAYS_MAX);
        let replay_pay = (0..self.beaten).map(|i| c.stage_pay(i, false)).max().unwrap_or(0);
        coins += replays * replay_pay;
        (coins, gems)
    }

    /// What a reward is worth in coins and gems: a skin not owned yet counts as its price.
    fn worth(&self, r: &Reward) -> (i64, i64) {
        let c = content();
        let (mut coins, mut gems) = (r.coins, r.gems);
        for id in r.skins.iter().filter(|id| !self.owns(id)) {
            let (skin, _) = c.item(id).expect("content.json checks reward items");
            match skin.currency {
                Currency::Coins => coins += skin.price,
                Currency::Gems => gems += skin.price,
            }
        }
        (coins, gems)
    }

    /// Everything the game shows, as JSON.
    pub fn view(&self, day: i64, version: i64) -> View {
        let c = content();
        let mut owned = c.default_owned();
        owned.extend(self.owned.iter().cloned());
        View {
            date: date_string(day),
            version,
            coins: self.coins,
            gems: self.gems,
            beaten: self.beaten,
            main_claimed: self.main_claimed,
            mission_tiers: self.mission_tiers.clone(),
            stats: self.stats.clone(),
            owned,
            deck: DeckView::of(self.deck()),
            decks: self.decks.iter().map(|d| DeckView::of(d)).collect(),
            active_deck: self.active_deck,
            board: self.board.clone(),
            daily: self
                .daily
                .iter()
                .map(|q| {
                    let d = &c.daily[q.i];
                    DailyView { i: q.i, stat: d.stat.clone(), target: d.target, coins: d.reward.coins, progress: q.progress, claimed: q.claimed }
                })
                .collect(),
            daily_bonus: self.daily_bonus,
            imported: self.imported,
            importable: self.importable(),
            trophies: self.trophies,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DeckView {
    pub version: u32,
    pub skins: Vec<String>,
}

impl DeckView {
    fn of(skins: &[String]) -> DeckView {
        DeckView { version: 1, skins: skins.to_vec() }
    }
}

#[derive(Debug, Serialize)]
pub struct DailyView {
    pub i: usize,
    pub stat: String,
    pub target: i64,
    pub coins: i64,
    pub progress: i64,
    pub claimed: bool,
}

/// The profile as GET /v1/profile sends it. `date` is the server's UTC day; `owned`
/// includes the starter skins; `daily` repeats each quest's stat, target and coins so an
/// older game still shows the server's numbers.
#[derive(Debug, Serialize)]
pub struct View {
    pub date: String,
    pub version: i64,
    pub coins: i64,
    pub gems: i64,
    pub beaten: usize,
    pub main_claimed: usize,
    pub mission_tiers: BTreeMap<String, usize>,
    pub stats: BTreeMap<String, i64>,
    pub owned: Vec<String>,
    /// The active preset, for games before presets.
    pub deck: DeckView,
    pub decks: Vec<DeckView>,
    pub active_deck: usize,
    pub board: String,
    pub daily: Vec<DailyView>,
    pub daily_bonus: bool,
    pub imported: bool,
    /// Nothing earned yet and nothing uploaded: POST /v1/profile/import would take the
    /// phone's progress.
    pub importable: bool,
    pub trophies: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 20_792; // 2026-12-05

    fn report(stage: usize, won: bool) -> Report {
        Report {
            id: uuid::Uuid::new_v4().to_string(),
            stage,
            won,
            score: 3000,
            lines: 20,
            sent: 4,
            quads: 1,
            skills: BTreeMap::from([("freeze".into(), 3), ("drill".into(), 2)]),
            seconds: 120.0,
        }
    }

    fn code(r: Result<(), ApiError>) -> &'static str {
        r.err().map(|e| e.code()).unwrap_or("ok")
    }

    #[test]
    fn dates() {
        assert_eq!(date_string(0), "1970-01-01");
        assert_eq!(date_string(-1), "1969-12-31");
        assert_eq!(date_string(11_016), "2000-02-29");
        assert_eq!(date_string(DAY), "2026-12-05");
        assert_eq!(utc_day(DAY * 86_400 + 86_399), DAY, "23:59:59 UTC is still today");
        assert_eq!(utc_day(DAY * 86_400 + 86_400), DAY + 1, "midnight UTC is the next day");
    }

    #[test]
    fn daily_picks() {
        let c = content();
        let a = pick_daily(c, DAY, 0);
        assert_eq!(a, pick_daily(c, DAY, 0), "the same all day");
        assert_eq!(a.len(), c.daily_count);
        let mut uniq = a.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), a.len(), "no quest twice");
        for day in DAY..DAY + 200 {
            for i in pick_daily(c, day, 0) {
                let stat = &c.daily[i].stat;
                assert!(!["skill_shield", "skill_quake"].contains(&stat.as_str()), "locked skill quest on day {day}");
            }
        }
        let days: Vec<Vec<usize>> = (DAY..DAY + 30).map(|d| pick_daily(c, d, 50)).collect();
        assert!(days.windows(2).any(|w| w[0] != w[1]), "quests change from day to day");
    }

    #[test]
    fn refresh_resets_at_a_new_day() {
        let mut p = Profile::new();
        p.refresh_daily(DAY);
        p.daily[0].progress = 5;
        p.daily_bonus = true;
        p.refresh_daily(DAY);
        assert_eq!(p.daily[0].progress, 5, "same day: kept");
        p.refresh_daily(DAY + 1);
        assert_eq!((p.daily_date.as_deref(), p.daily[0].progress, p.daily_bonus), (Some("2026-12-06"), 0, false));
    }

    #[test]
    fn stage_wins_pay_once_in_full() {
        let mut p = Profile::new();
        p.refresh_daily(DAY);
        let mut ch = Changes::default();
        assert_eq!(p.apply_report(&mut ch, &report(0, true)), Ok(20));
        assert_eq!(p.beaten, 1);
        assert_eq!(p.apply_report(&mut ch, &report(0, true)), Ok(4), "a replay pays 20%");
        assert_eq!(p.apply_report(&mut ch, &report(1, false)), Ok(0));
        assert_eq!(p.beaten, 1, "a loss doesn't open the next stage");
        assert!(p.apply_report(&mut ch, &report(2, true)).is_err(), "can't skip a stage");
        assert_eq!(p.coins, 24);
        let reasons: Vec<&str> = ch.ledger.iter().map(|e| e.reason.as_str()).collect();
        assert_eq!(reasons[0], "stage:0");
        assert!(reasons[1].starts_with("replay:0:"), "a replay's reason has the report id");
        assert_eq!(ch.ledger[1].coins_after, 24);
        assert_eq!(p.stats["played"], 3);
        assert_eq!(p.stats["won"], 2);
        assert_eq!(p.stats["skill_freeze"], 9);
        assert_eq!(p.stats["skills"], 15);
        assert_eq!(p.stats["best_score"], 3000);
    }

    #[test]
    fn reports_counts_for_todays_quests() {
        let mut p = Profile::new();
        p.refresh_daily(DAY);
        let mut ch = Changes::default();
        p.apply_report(&mut ch, &report(0, true)).unwrap();
        p.apply_report(&mut ch, &report(1, true)).unwrap();
        let c = content();
        for q in &p.daily {
            let want = match c.daily[q.i].stat.as_str() {
                "won" | "played" => 2,
                "lines" => 40,
                "sent" => 8,
                "skills" => 10,
                "skill_freeze" => 6,
                "quads" => 2,
                "best_score" => 3000,
                _ => 0,
            };
            assert_eq!(q.progress, want, "{}", c.daily[q.i].stat);
        }
    }

    #[test]
    fn report_limits() {
        let p = Profile::new();
        assert_eq!(p.check_report(&report(0, true)), Ok(()));
        let bad = [
            Report { id: "not-a-uuid".into(), ..report(0, true) },
            Report { stage: 50, ..report(0, true) },
            Report { seconds: 0.0, ..report(0, true) },
            Report { seconds: f64::NAN, ..report(0, true) },
            Report { seconds: 99_999.0, ..report(0, true) },
            Report { lines: -1, ..report(0, true) },
            Report { lines: 1000, seconds: 30.0, ..report(0, true) },
            Report { quads: 6, ..report(0, true) },
            Report { score: 10_000_000, ..report(0, true) },
            Report { sent: 500, ..report(0, true) },
            Report { skills: BTreeMap::from([("freeze".into(), 5000)]), ..report(0, true) },
            Report { skills: BTreeMap::from([("bomb".into(), 1)]), ..report(0, true) },
            Report { skills: BTreeMap::from([("laser".into(), 1)]), ..report(0, true) },
        ];
        for r in bad {
            assert!(p.check_report(&r).is_err(), "{r:?}");
        }
        let strong = Report { lines: 300, quads: 40, score: 400_000, sent: 200, seconds: 600.0, ..report(0, true) };
        assert_eq!(p.check_report(&strong), Ok(()), "a long strong match is fine");
    }

    #[test]
    fn main_quests_pay_once_in_order() {
        let mut p = Profile::new();
        let mut ch = Changes::default();
        assert_eq!(code(p.claim_main(&mut ch, 0)), "not_ready");
        p.beaten = 1;
        assert_eq!(code(p.claim_main(&mut ch, 1)), "invalid", "not the open one");
        assert_eq!(code(p.claim_main(&mut ch, 0)), "ok");
        assert_eq!(code(p.claim_main(&mut ch, 0)), "already_claimed", "sent twice: paid once");
        assert_eq!(p.coins, 50);
        assert_eq!(code(p.claim_main(&mut ch, 1)), "not_ready", "no skill in the deck yet");
        p.decks[0][0] = "drill".into();
        assert_eq!(code(p.claim_main(&mut ch, 1)), "ok");
        assert_eq!(p.gems, 5);
        p.stats.insert("lines".into(), 50);
        p.stats.insert("skills".into(), 10);
        assert_eq!(code(p.claim_main(&mut ch, 2)), "ok");
        assert_eq!(code(p.claim_main(&mut ch, 3)), "ok");
        assert!(p.owns("glacier@7"));
        assert_eq!(ch.paid().skins, ["glacier@7"]);
        assert_eq!(ch.items, [("glacier@7".to_string(), "reward")]);
        assert_eq!(p.stat("owned"), 1);
    }

    #[test]
    fn a_reward_skin_already_owned_pays_its_price() {
        let mut p = Profile::new();
        p.owned.push("glacier@7".into());
        p.main_claimed = 3;
        p.stats.insert("skills".into(), 10);
        let mut ch = Changes::default();
        p.claim_main(&mut ch, 3).unwrap();
        assert_eq!((p.coins, p.gems, ch.items.len()), (170, 0, 0));
        assert_eq!(ch.ledger[0].reason, "main:3");
    }

    #[test]
    fn daily_claims_and_bonus() {
        let c = content();
        let mut p = Profile::new();
        p.refresh_daily(DAY);
        let mut ch = Changes::default();
        assert_eq!(code(p.claim_daily(&mut ch, 0)), "not_ready");
        assert_eq!(code(p.claim_daily(&mut ch, 3)), "invalid");
        assert_eq!(code(p.claim_daily_bonus(&mut ch)), "not_ready");
        let mut coins = 0;
        for slot in 0..3 {
            p.daily[slot].progress = c.daily[p.daily[slot].i].target;
            assert_eq!(code(p.claim_daily(&mut ch, slot)), "ok");
            assert_eq!(code(p.claim_daily(&mut ch, slot)), "already_claimed");
            coins += c.daily[p.daily[slot].i].reward.coins;
        }
        assert_eq!(code(p.claim_daily_bonus(&mut ch)), "ok");
        assert_eq!(code(p.claim_daily_bonus(&mut ch)), "already_claimed");
        assert_eq!((p.coins, p.gems), (coins + 100, 10));
        assert_eq!(ch.ledger[0].reason, "daily:2026-12-05:0");
        assert_eq!(ch.ledger[3].reason, "daily_bonus:2026-12-05");
        p.refresh_daily(DAY + 1);
        assert_eq!(code(p.claim_daily_bonus(&mut ch)), "not_ready", "a new day, a new bonus");
    }

    #[test]
    fn missions_and_levels() {
        let mut p = Profile::new();
        let mut ch = Changes::default();
        assert_eq!(code(p.claim_mission(&mut ch, "beaten", 0)), "not_ready");
        assert_eq!(code(p.claim_mission(&mut ch, "jumps", 0)), "invalid");
        p.beaten = 50;
        assert_eq!(code(p.claim_mission(&mut ch, "beaten", 1)), "invalid", "tiers go in order");
        for tier in 0..5 {
            assert_eq!(code(p.claim_mission(&mut ch, "beaten", tier)), "ok");
        }
        assert_eq!(code(p.claim_mission(&mut ch, "beaten", 4)), "already_claimed");
        // tiers 0..5 pay 50+100+200+300+400 coins and 5+5+10+10+15 gems; the 5th claim is level 2: +20
        assert_eq!((p.coins, p.gems), (1050, 65));
        assert_eq!(ch.ledger[4], Entry { reason: "mission:beaten:4".into(), coins: 400, gems: 35, coins_after: 1050, gems_after: 65 });
        assert_eq!(code(p.claim_mission(&mut ch, "beaten", 5)), "ok");
        assert_eq!(code(p.claim_mission(&mut ch, "beaten", 6)), "invalid", "all tiers claimed");
    }

    #[test]
    fn shop() {
        let mut p = Profile::new();
        let mut ch = Changes::default();
        assert_eq!(code(p.buy(&mut ch, "glacier@7")), "not_enough");
        p.coins = 1000;
        assert_eq!(code(p.buy(&mut ch, "glacier@7")), "ok");
        assert_eq!(code(p.buy(&mut ch, "glacier@7")), "owned");
        assert_eq!(code(p.buy(&mut ch, "drill@3")), "owned", "a starter skin");
        assert_eq!(code(p.buy(&mut ch, "aegis@0")), "locked", "Shield opens after the first champion");
        assert_eq!(code(p.buy(&mut ch, "glacier@9")), "invalid");
        assert_eq!(code(p.buy(&mut ch, "nova")), "invalid", "a block skin needs a shape");
        assert_eq!(code(p.buy(&mut ch, "obsidian")), "not_enough", "sold for gems");
        assert_eq!(code(p.buy(&mut ch, "midnight")), "ok");
        p.beaten = 10;
        assert_eq!(code(p.buy(&mut ch, "aegis@0")), "ok");
        assert_eq!(p.coins, 1000 - 170 - 300 - 100);
        assert_eq!(ch.ledger.iter().map(|e| e.reason.as_str()).collect::<Vec<_>>(), ["buy:glacier@7", "buy:midnight", "buy:aegis@0"]);
        assert_eq!(ch.paid(), Paid::default(), "buying isn't a reward");
        assert_eq!(p.stat("owned"), 3);
    }

    #[test]
    fn deck_needs_owned_skins() {
        let mut p = Profile::new();
        let mut skins = vec!["default".to_string(); 9];
        skins[2] = "freeze".into();
        assert_eq!(code(p.set_deck(&skins, "arena")), "ok");
        assert_eq!(p.stat("deck_skills"), 1);
        skins[7] = "glacier".into();
        assert_eq!(code(p.set_deck(&skins, "arena")), "not_owned");
        p.owned.push("glacier@7".into());
        assert_eq!(code(p.set_deck(&skins, "arena")), "ok");
        assert_eq!(code(p.set_deck(&skins, "midnight")), "not_owned");
        assert_eq!(code(p.set_deck(&skins, "glacier")), "not_owned", "not a board");
        assert_eq!(code(p.set_deck(&skins[..8], "arena")), "bad_deck");
        assert_eq!((p.deck()[7].as_str(), p.board.as_str()), ("glacier", "arena"));
    }

    #[test]
    fn presets_switch_and_edit_the_active_one() {
        let mut p = Profile::new();
        p.owned.push("glacier@7".into());
        assert_eq!((p.decks.len(), p.active_deck), (PRESETS, 0));
        assert_eq!(code(p.select_deck(2)), "ok");
        assert_eq!(code(p.set_deck(&deck(&[(7, "glacier")]), "arena")), "ok");
        assert_eq!(p.decks[2], deck(&[(7, "glacier")]));
        assert_eq!(p.decks[0], deck(&[]), "other presets stay");
        assert_eq!(p.stat("deck_skills"), 1, "the active preset counts");
        assert_eq!(code(p.select_deck(0)), "ok");
        assert_eq!(p.stat("deck_skills"), 0);
        assert_eq!(code(p.select_deck(PRESETS)), "bad_deck");
        assert_eq!(p.active_deck, 0);
        let v = p.view(DAY, 1);
        assert_eq!((v.deck.skins.clone(), v.decks.len(), v.active_deck), (deck(&[]), PRESETS, 0));
        assert_eq!(v.decks[2].skins, deck(&[(7, "glacier")]));
    }

    #[test]
    fn a_profile_from_before_presets_migrates() {
        let old = deck(&[(3, "drill")]);
        assert_eq!(Profile::stored_decks(old.clone(), vec![], 0), (vec![old.clone(); PRESETS], 0), "the deck goes in every preset");
        assert_eq!(Profile::stored_decks(vec![], vec![], 0), (Profile::new().decks, 0), "a new profile");
        let three = vec![deck(&[]), old.clone(), deck(&[])];
        assert_eq!(Profile::stored_decks(deck(&[]), three.clone(), 1), (three.clone(), 1));
        assert_eq!(Profile::stored_decks(deck(&[]), three.clone(), 7), (three, 0), "a bad index");
        assert_eq!(Profile::stored_decks(old.clone(), vec![old.clone()], 0).0.len(), PRESETS, "a short list");
    }

    #[test]
    fn an_upload_with_presets_keeps_them() {
        let mut p = Profile::new();
        let mut im = honest();
        im.decks = vec![deck(&[]), deck(&[(7, "glacier")]), deck(&[(1, "glacier")])];
        im.active_deck = 1;
        im.deck = im.decks[1].clone();
        let clamped = p.import(&mut Changes::default(), &im, DAY).unwrap();
        assert_eq!(clamped, ["deck"], "glacier isn't owned on shape 1");
        assert_eq!(p.decks, [deck(&[]), deck(&[(7, "glacier")]), deck(&[])]);
        assert_eq!((p.active_deck, p.deck()), (1, im.decks[1].as_slice()));
    }

    fn deck(slots: &[(usize, &str)]) -> Vec<String> {
        let mut d = vec!["default".to_string(); 9];
        for &(p, look) in slots {
            d[p] = look.into();
        }
        d
    }

    /// A real player's save after 12 stages and a month of play.
    fn honest() -> Import {
        Import {
            coins: 500,
            gems: 20,
            beaten: 12,
            main_claimed: 5,
            mission_tiers: BTreeMap::from([("beaten".into(), 2), ("lines".into(), 2)]),
            stats: BTreeMap::from([
                ("played".into(), 30),
                ("won".into(), 15),
                ("lines".into(), 600),
                ("skills".into(), 80),
                ("skill_drill".into(), 80),
                ("sent".into(), 100),
                ("quads".into(), 5),
                ("best_score".into(), 9000),
            ]),
            owned: vec!["drill@0".into(), "glacier@7".into(), "aegis@0".into(), "midnight".into()],
            deck: deck(&[(0, "aegis"), (3, "drill"), (7, "glacier")]),
            board: "midnight".into(),
            ..Import::default()
        }
    }

    #[test]
    fn importable_means_nothing_earned() {
        let mut p = Profile::new();
        assert!(p.importable());
        p.stats.insert("online_played".into(), 3);
        p.decks[0][0] = "drill".into();
        assert!(p.importable(), "online matches and a starter deck don't count");
        for change in [
            |p: &mut Profile| p.coins = 1,
            |p: &mut Profile| p.beaten = 1,
            |p: &mut Profile| p.owned.push("midnight".into()),
            |p: &mut Profile| _ = p.stats.insert("played".into(), 1),
            |p: &mut Profile| _ = p.mission_tiers.insert("lines".into(), 1),
            |p: &mut Profile| p.imported = true,
        ] {
            let mut q = p.clone();
            change(&mut q);
            assert!(!q.importable(), "{q:?}");
        }
    }

    #[test]
    fn an_honest_save_comes_over_whole() {
        let mut p = Profile::new();
        p.stats.insert("online_played".into(), 2);
        p.refresh_daily(DAY);
        let mut ch = Changes::default();
        let im = honest();
        assert_eq!(p.import(&mut ch, &im, DAY).map_err(|e| e.code()), Ok(vec![]), "nothing clamped");
        assert_eq!((p.coins, p.gems, p.beaten, p.main_claimed), (500, 20, 12, 5));
        assert_eq!(p.mission_tiers, BTreeMap::from([("beaten".into(), 2), ("lines".into(), 2)]));
        assert_eq!((p.stats["lines"], p.stats["online_played"]), (600, 2), "online matches kept");
        assert_eq!(p.owned, ["glacier@7", "aegis@0", "midnight"], "the starter skin isn't stored");
        assert_eq!((p.deck(), p.board.as_str()), (im.deck.as_slice(), "midnight"));
        assert_eq!((p.decks.len(), p.decks[2].as_slice()), (PRESETS, im.deck.as_slice()), "an older game's deck goes in every preset");
        assert_eq!(ch.ledger, [Entry { reason: "import".into(), coins: 500, gems: 20, coins_after: 500, gems_after: 20 }]);
        assert!(ch.items.iter().all(|(_, s)| *s == "import") && ch.items.len() == 3);
        assert!(p.imported && !p.importable());
        let c = content();
        assert_eq!(p.daily.iter().map(|q| q.i).collect::<Vec<_>>(), pick_daily(c, DAY, 12), "quests picked again for 12 stages");
        assert_eq!(code(p.import(&mut Changes::default(), &im, DAY).map(|_| ())), "already_imported", "once");
    }

    #[test]
    fn play_goes_on_after_an_upload() {
        let mut p = Profile::new();
        p.refresh_daily(DAY);
        p.import(&mut Changes::default(), &honest(), DAY).unwrap();
        let mut ch = Changes::default();
        assert!(p.apply_report(&mut ch, &report(13, true)).is_err(), "stage 14 isn't open");
        assert_eq!(p.apply_report(&mut ch, &report(12, true)), Ok(c_reward(12)), "stage 13 pays in full");
        assert_eq!(code(p.claim_main(&mut ch, 5)), "ok", "the next main quest: a quad");
        assert!(p.owns("diamond_bit@0"));
        assert_eq!(code(p.claim_mission(&mut ch, "beaten", 1)), "already_claimed", "uploaded tiers count as claimed");
        assert_eq!(code(p.claim_mission(&mut ch, "beaten", 2)), "not_ready");
        assert_eq!(code(p.claim_mission(&mut ch, "played", 0)), "ok", "31 matches played");
        assert_eq!(code(p.buy(&mut ch, "midnight")), "owned", "uploaded items are owned");
        assert!(ch.ledger.iter().all(|e| e.reason != "import"));
    }

    fn c_reward(stage: usize) -> i64 {
        content().stage_pay(stage, true)
    }

    #[test]
    fn an_account_with_progress_keeps_it() {
        let mut p = Profile::new();
        p.refresh_daily(DAY);
        p.apply_report(&mut Changes::default(), &report(0, false)).unwrap();
        let before = p.clone();
        assert_eq!(code(p.import(&mut Changes::default(), &honest(), DAY).map(|_| ())), "not_empty");
        assert_eq!(p, before);
    }

    #[test]
    fn an_edited_save_is_clamped() {
        let mut p = Profile::new();
        let mut ch = Changes::default();
        let im = Import {
            coins: 1_000_000,
            gems: -5,
            beaten: 99,
            main_claimed: 40,
            mission_tiers: BTreeMap::from([("lines".into(), 9), ("jumps".into(), 1)]),
            stats: BTreeMap::from([("lines".into(), i64::MAX), ("sent".into(), -7), ("cheats".into(), 1)]),
            owned: vec!["glacier@9".into(), "laser@1".into(), "glacier@7".into(), "glacier@7".into()],
            deck: deck(&[(1, "glacier")]),
            board: "nowhere".into(),
            ..Import::default()
        };
        let clamped = p.import(&mut ch, &im, DAY).unwrap();
        for f in ["beaten", "main_claimed", "mission_tiers", "stats", "owned", "deck", "board", "coins", "gems"] {
            assert!(clamped.contains(&f), "{f} clamped: {clamped:?}");
        }
        assert_eq!(p.beaten, 50);
        assert_eq!((p.stats["lines"], p.stats.get("sent"), p.stats.get("cheats")), (limits::IMPORT_STAT_MAX, None, None));
        assert_eq!((p.stats["won"], p.stats["played"]), (50, 50), "50 stages need 50 wins");
        assert_eq!(p.mission_tiers.get("lines"), Some(&4), "all 4 tiers met");
        assert_eq!(p.owned, ["glacier@7"], "real items, once");
        assert_eq!(p.deck(), Profile::new().deck(), "glacier isn't owned on shape 1");
        assert_eq!(p.board, "arena");
        let c = content();
        // Main quests stop at "deck_skills" (no skill in the deck), so 1 is claimed.
        assert_eq!(p.main_claimed, 1);
        let days = 50 / limits::IMPORT_MATCHES_PER_DAY;
        // Stages, main quest 0, the 4 lines tiers, 16 days of daily quests, minus glacier.
        let coins = c.stages.rewards.iter().sum::<i64>() + 50 + (50 + 100 + 200 + 300) + days * (120 + 100 + 100 + 100) - 170;
        assert_eq!(p.coins, coins);
        assert_eq!(p.gems, 0, "negative clamped to 0");
    }

    #[test]
    fn items_that_cost_more_than_was_earned_are_dropped() {
        let mut p = Profile::new();
        let mut ch = Changes::default();
        let im = Import {
            beaten: 2, // 20 + 24 coins; 2 matches are no day of daily quests
            owned: vec!["glacier@7".into(), "midnight".into()],
            deck: deck(&[(7, "glacier")]),
            board: "midnight".into(),
            ..Import::default()
        };
        p.import(&mut ch, &im, DAY).unwrap();
        assert!(p.owned.is_empty(), "neither fits in 44 coins: {:?}", p.owned);
        assert_eq!((p.deck(), p.board.as_str(), p.coins), (Profile::new().deck(), "arena", 0));
        assert!(ch.ledger.is_empty() && ch.items.is_empty());
        assert!(p.imported, "an upload that pays nothing still counts");
    }

    #[test]
    fn free_items_are_not_collected() {
        let mut p = Profile::new();
        p.owned = vec!["shield@1".into(), "shield@2".into(), "drill@0".into()];
        assert_eq!(p.stat("owned"), 1, "shield@1 is Shield's own shape (old saves); drill is a starter");
    }
}
