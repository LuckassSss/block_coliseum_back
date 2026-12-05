//! Game progress of a signed-in player, by the server's rules (content.json): campaign
//! reports, quest and mission claims, the shop and the deck. Pure logic on a `Profile` in
//! memory; routes.rs loads it from the database, applies one request and saves it in one
//! transaction. Mirrors the game's `Campaign`, which keeps the same rules for players
//! without an account.

pub mod routes;

use std::collections::{BTreeMap, HashMap};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::api::ApiError;
use crate::sim::{
    content::{Content, Currency, Kind, Reward},
    content,
    rng::SplitMix64,
    Deck, SLOTS,
};

/// Limits for campaign reports, which the phone sends and the server can't replay. They
/// are generous on purpose: they stop impossible numbers, not good players.
pub mod limits {
    /// Longest match a report may claim, in seconds.
    pub const MAX_SECONDS: f64 = 7200.0;
    /// Pieces per second no player keeps up for a whole match.
    pub const PIECES_PER_SEC: f64 = 8.0;
    /// Reports in one sync request.
    pub const REPORTS_PER_SYNC: usize = 100;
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
    /// A look id per shape.
    pub deck: Vec<String>,
    pub board: String,
    /// The UTC day `daily` was picked for, "2026-12-05".
    pub daily_date: Option<String>,
    pub daily: Vec<DailyQuest>,
    pub daily_bonus: bool,
    /// Items collected (bought, won, uploaded); the starter skins aren't listed.
    pub owned: Vec<String>,
    /// The phone's local progress was uploaded (once).
    pub imported: bool,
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
            deck: vec![c.default_look.clone(); SLOTS],
            board: c.default_board.clone(),
            daily_date: None,
            daily: Vec::new(),
            daily_bonus: false,
            owned: Vec::new(),
            imported: false,
        }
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
            "deck_skills" => self.deck.iter().filter(|l| c.block(l).is_some_and(|s| !s.skill.is_empty())).count() as i64,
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
    fn pay(&mut self, ch: &mut Changes, reason: String, coins: i64, gems: i64) {
        if coins == 0 && gems == 0 {
            return;
        }
        self.coins += coins;
        self.gems += gems;
        ch.ledger.push(Entry { reason, coins, gems, coins_after: self.coins, gems_after: self.gems });
    }

    /// Pays a reward: coins, gems and skins; a skin already owned pays its price instead.
    fn grant(&mut self, ch: &mut Changes, reason: String, r: &Reward) {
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
        let skills = r.skills_total();
        let mut add: Vec<(String, i64)> = vec![
            ("played".into(), 1),
            ("won".into(), r.won as i64),
            ("lines".into(), r.lines),
            ("sent".into(), r.sent),
            ("quads".into(), r.quads),
            ("skills".into(), skills),
        ];
        add.extend(r.skills.iter().map(|(k, &n)| (format!("skill_{k}"), n)));
        for (k, n) in &add {
            *self.stats.entry(k.clone()).or_default() += n;
        }
        let best = self.stats.entry("best_score".into()).or_default();
        *best = (*best).max(r.score);
        let add: HashMap<String, i64> = add.into_iter().collect();
        let c = content();
        for q in &mut self.daily {
            let stat = &c.daily[q.i].stat;
            q.progress = if stat == "best_score" { q.progress.max(r.score) } else { q.progress + add.get(stat).copied().unwrap_or(0) };
        }
        if !r.won {
            return Ok(0);
        }
        let first = r.stage == self.beaten;
        let pay = c.stage_pay(r.stage, first);
        let reason = if first { format!("stage:{}", r.stage) } else { format!("replay:{}:{}", r.stage, r.id) };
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
        if self.stat(&q.stat) < q.target {
            return Err(refuse(StatusCode::FORBIDDEN, "not_ready", "This quest isn't done yet"));
        }
        self.grant(ch, format!("main:{n}"), &q.reward);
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
        let d = &c.daily[q.i];
        if q.progress < d.target {
            return Err(refuse(StatusCode::FORBIDDEN, "not_ready", "This quest isn't done yet"));
        }
        self.daily[slot].claimed = true;
        let date = self.daily_date.clone().unwrap_or_default();
        self.pay(ch, format!("daily:{date}:{slot}"), d.coins, 0);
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
        let b = &content().daily_bonus;
        let date = self.daily_date.clone().unwrap_or_default();
        self.pay(ch, format!("daily_bonus:{date}"), b.coins, b.gems);
        Ok(())
    }

    /// Claims tier `tier` (0-based) of the mission for `stat`, the next one. Every
    /// missions_per_level claims also pays level_gems.
    pub fn claim_mission(&mut self, ch: &mut Changes, stat: &str, tier: usize) -> Result<(), ApiError> {
        let c = content();
        let Some(m) = c.missions.iter().find(|m| m.stat == stat) else {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid", "No such mission"));
        };
        let done = self.mission_tiers.get(stat).copied().unwrap_or(0);
        if tier < done {
            return Err(conflict("Already claimed"));
        }
        if tier > done || tier >= m.targets.len() {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid", "This mission tier isn't open"));
        }
        if self.stat(stat) < m.targets[tier] {
            return Err(refuse(StatusCode::FORBIDDEN, "not_ready", "This mission isn't done yet"));
        }
        self.mission_tiers.insert(stat.to_string(), tier + 1);
        let claimed: usize = self.mission_tiers.values().sum();
        let level = if claimed as i64 % c.missions_per_level == 0 { c.level_gems } else { 0 };
        self.pay(ch, format!("mission:{stat}:{tier}"), c.mission_coins[tier], c.mission_gems[tier] + level);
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
        self.pay(ch, format!("buy:{item}"), coins, gems);
        self.owned.push(item.to_string());
        ch.items.push((item.to_string(), "buy"));
        Ok(())
    }

    /// Sets the deck (a look per shape) and the board: real skins, owned.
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
        self.deck = skins.to_vec();
        self.board = board.to_string();
        Ok(())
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
            deck: DeckView { version: 1, skins: self.deck.clone() },
            board: self.board.clone(),
            daily: self
                .daily
                .iter()
                .map(|q| {
                    let d = &c.daily[q.i];
                    DailyView { i: q.i, stat: d.stat.clone(), target: d.target, coins: d.coins, progress: q.progress, claimed: q.claimed }
                })
                .collect(),
            daily_bonus: self.daily_bonus,
            imported: self.imported,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DeckView {
    pub version: u32,
    pub skins: Vec<String>,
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
    pub deck: DeckView,
    pub board: String,
    pub daily: Vec<DailyView>,
    pub daily_bonus: bool,
    pub imported: bool,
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
        p.deck[0] = "drill".into();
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
            coins += c.daily[p.daily[slot].i].coins;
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
        assert_eq!((p.deck[7].as_str(), p.board.as_str()), ("glacier", "arena"));
    }

    #[test]
    fn free_items_are_not_collected() {
        let mut p = Profile::new();
        p.owned = vec!["shield@1".into(), "shield@2".into(), "drill@0".into()];
        assert_eq!(p.stat("owned"), 1, "shield@1 is Shield's own shape (old saves); drill is a starter");
    }
}
