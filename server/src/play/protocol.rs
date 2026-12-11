//! The 1 vs 1 match protocol: JSON text messages over the WebSocket at /v1/match/ws.
//! Every message is {"type": "<snake_case name>", "payload": {...}} ("payload" is left
//! out for messages without one). The game's side is tetris_coliseum godot/match.gd.
//!
//! Client -> server
//!   join_queue    {protocol_version, deck: {version: 1, skins: [9 look ids]}}
//!   piece_locked  BoardState: after every piece locks, and when junk arrives or the board tops out
//!   event         BoardEvent: an effect on the opponent (junk, freeze, rush) or a skill that fired
//!   topped_out    {score}: the board is out; its score is final
//!   leave         {}: give up (a loss)
//! Server -> client
//!   queued        {bots}: waiting for an opponent (a bot when `bots`)
//!   match_start   {room_id, seed (u64 as a decimal string), start_in, you, opponent, rules}:
//!                 play begins start_in real seconds later (the VS screen); until then the
//!                 room ignores everything but leaving
//!   opponent_board BoardState
//!   incoming      BoardEvent: apply it to your board (skill_fired: show it on theirs)
//!   match_end     {result: win|loss|draw, reason: score|timeout|disconnect, your_score, opponent_score,
//!                 trophies?: {change, total}}: trophies only when they were saved (a database
//!                 error leaves it out); older games ignore it, so no new protocol version
//!   error         {code, message}: message is for the player; the server closes after some codes
//!
//! One match per connection: after match_end the server closes it. Connect again to play again.
//! The server pings every 5 s and closes a connection it hears nothing from for 15 s. A newer
//! connection of the same account takes over: the older one gets error `replaced` and closes.
//! A connection that sends far more messages than a game does gets error `flood` and closes.
//!
//! The room's referee (referee.rs) checks what a player reports: numbers held to what their
//! locks allow, junk paid for by cleared lines, freeze and rush by the skill that makes them.
//! Messages it refuses are dropped without a reply (a real game never sends them).

use serde::{Deserialize, Serialize};

use crate::sim::{
    board::{Effect, Skill, GARBAGE, H, W},
    Outcome,
};

/// 2: match_start has start_in. A version 1 game would play through the countdown, with
/// its pieces dropped, so it is asked to update.
pub const PROTOCOL_VERSION: u32 = 2;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ClientMsg {
    JoinQueue { protocol_version: u32, deck: DeckData },
    PieceLocked(BoardState),
    Event(BoardEvent),
    ToppedOut { score: i64 },
    Leave,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ServerMsg {
    Queued { bots: bool },
    MatchStart { room_id: String, seed: String, start_in: f64, you: PlayerInfo, opponent: PlayerInfo, rules: Rules },
    OpponentBoard(BoardState),
    Incoming(BoardEvent),
    MatchEnd {
        result: Outcome,
        reason: EndReason,
        your_score: i64,
        opponent_score: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trophies: Option<TrophyChange>,
    },
    Error { code: String, message: String },
}

/// A player's trophies after a match: how many it added (negative: lost) and the new total.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TrophyChange {
    pub change: i64,
    pub total: i64,
}

/// The deck as the game saves it (`Loadout.to_dict`).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct DeckData {
    pub version: u32,
    pub skins: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct PlayerInfo {
    pub name: String,
    pub is_bot: bool,
    pub deck: DeckData,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Rules {
    pub gem_passives: bool,
    /// Game seconds before the scores decide.
    pub max_secs: f64,
    /// Debug: how much faster than real time boards run (1 in real matches).
    pub speed: f64,
}

/// What the opponent's mini board shows: 9x18 colors (0 empty, 1-9 a shape's color,
/// 10 junk), row by row from the top, plus the numbers under it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct BoardState {
    pub grid: Vec<u8>,
    pub score: i64,
    pub lines: i32,
    pub pending_junk: i32,
    pub over: bool,
    /// Redline (Rush gem) pieces on the board: they make the opponent fall faster.
    #[serde(default)]
    pub redline: i32,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BoardEvent {
    Junk { rows: i32 },
    Freeze { secs: f64 },
    Rush { secs: f64 },
    /// Display only: a skill fired on the sender's board ("FREEZE x2!").
    SkillFired { skill: String, power: f64 },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Score,
    Timeout,
    Disconnect,
}

impl Serialize for Outcome {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(match self {
            Outcome::Win => "win",
            Outcome::Loss => "loss",
            Outcome::Draw => "draw",
        })
    }
}

impl<'de> Deserialize<'de> for Outcome {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match String::deserialize(d)?.as_str() {
            "win" => Ok(Outcome::Win),
            "loss" => Ok(Outcome::Loss),
            "draw" => Ok(Outcome::Draw),
            other => Err(serde::de::Error::custom(format!("unknown result {other}"))),
        }
    }
}

// The largest single effect the game can make: a full set (x4) of the strongest skill.
const MAX_JUNK_ROWS: i32 = H as i32;
const MAX_EFFECT_SECS: f64 = 12.0;
const MAX_POWER: f64 = 4.0;

impl BoardState {
    /// Rejects a board no game could send. Its numbers are checked by the referee.
    pub fn check(&self) -> Result<(), &'static str> {
        if self.grid.len() != W * H || self.grid.iter().any(|&c| c as i32 > GARBAGE) {
            return Err("bad grid");
        }
        if self.score < 0 || self.lines < 0 || self.pending_junk < 0 || !(0..=3).contains(&self.redline) {
            return Err("bad numbers");
        }
        Ok(())
    }
}

impl BoardEvent {
    /// Rejects an effect larger than any the game can make.
    pub fn check(&self) -> Result<(), &'static str> {
        let ok = match self {
            BoardEvent::Junk { rows } => (1..=MAX_JUNK_ROWS).contains(rows),
            BoardEvent::Freeze { secs } | BoardEvent::Rush { secs } => secs.is_finite() && *secs > 0.0 && *secs <= MAX_EFFECT_SECS,
            BoardEvent::SkillFired { skill, power } => {
                Skill::from_name(skill).is_some() && power.is_finite() && (1.0..=MAX_POWER).contains(power)
            }
        };
        if ok {
            Ok(())
        } else {
            Err("bad event")
        }
    }

    /// The effect on the receiving board; None for display-only events.
    pub fn effect(&self) -> Option<Effect> {
        match *self {
            BoardEvent::Junk { rows } => Some(Effect::Junk(rows)),
            BoardEvent::Freeze { secs } => Some(Effect::Freeze(secs)),
            BoardEvent::Rush { secs } => Some(Effect::Rush(secs)),
            BoardEvent::SkillFired { .. } => None,
        }
    }

    pub fn from_effect(e: Effect) -> BoardEvent {
        match e {
            Effect::Junk(rows) => BoardEvent::Junk { rows },
            Effect::Freeze(secs) => BoardEvent::Freeze { secs },
            Effect::Rush(secs) => BoardEvent::Rush { secs },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The JSON exactly as match.gd sends it.
    #[test]
    fn reads_what_the_game_sends() {
        let join: ClientMsg = serde_json::from_value(json!({"type": "join_queue", "payload": {
            "protocol_version": 1, "deck": {"version": 1, "skins": ["default", "drill"]}}}))
        .unwrap();
        assert!(matches!(join, ClientMsg::JoinQueue { protocol_version: 1, ref deck } if deck.skins.len() == 2));
        let grid = vec![0u8; W * H];
        let locked: ClientMsg = serde_json::from_value(json!({"type": "piece_locked", "payload": {
            "grid": grid, "score": 120, "lines": 1, "pending_junk": 0, "over": false, "redline": 0}}))
        .unwrap();
        assert!(matches!(locked, ClientMsg::PieceLocked(ref b) if b.score == 120 && b.check().is_ok()));
        let ev: ClientMsg =
            serde_json::from_value(json!({"type": "event", "payload": {"kind": "freeze", "secs": 1.5}})).unwrap();
        assert!(matches!(ev, ClientMsg::Event(BoardEvent::Freeze { secs }) if secs == 1.5));
        let fired: ClientMsg = serde_json::from_value(
            json!({"type": "event", "payload": {"kind": "skill_fired", "skill": "drill", "power": 1.0}}),
        )
        .unwrap();
        assert!(matches!(fired, ClientMsg::Event(ref e) if e.check().is_ok() && e.effect().is_none()));
        assert!(matches!(serde_json::from_value(json!({"type": "leave"})).unwrap(), ClientMsg::Leave));
        assert!(matches!(
            serde_json::from_value(json!({"type": "topped_out", "payload": {"score": 5}})).unwrap(),
            ClientMsg::ToppedOut { score: 5 }
        ));
        assert!(serde_json::from_value::<ClientMsg>(json!({"type": "hack"})).is_err());
    }

    #[test]
    fn writes_what_the_game_reads() {
        let start = ServerMsg::MatchStart {
            room_id: "r".into(),
            seed: u64::MAX.to_string(),
            start_in: 3.0,
            you: PlayerInfo { name: "me".into(), is_bot: false, deck: DeckData { version: 1, skins: vec![] } },
            opponent: PlayerInfo { name: "Bot".into(), is_bot: true, deck: DeckData { version: 1, skins: vec![] } },
            rules: Rules { gem_passives: false, max_secs: 600.0, speed: 1.0 },
        };
        let v = serde_json::to_value(&start).unwrap();
        assert_eq!(v["type"], "match_start");
        assert_eq!(v["payload"]["seed"], "18446744073709551615", "the seed is a string: JSON numbers lose bits");
        assert_eq!(v["payload"]["opponent"]["is_bot"], true);
        assert_eq!(v["payload"]["start_in"], 3.0);
        let end = ServerMsg::MatchEnd { result: Outcome::Draw, reason: EndReason::Timeout, your_score: 3, opponent_score: 3, trophies: None };
        assert_eq!(
            serde_json::to_value(&end).unwrap(),
            json!({"type": "match_end", "payload": {"result": "draw", "reason": "timeout", "your_score": 3, "opponent_score": 3}})
        );
        let inc = ServerMsg::Incoming(BoardEvent::Junk { rows: 2 });
        assert_eq!(serde_json::to_value(&inc).unwrap(), json!({"type": "incoming", "payload": {"kind": "junk", "rows": 2}}));
    }

    #[test]
    fn refuses_impossible_boards_and_events() {
        let mut b = BoardState { grid: vec![0; W * H], score: 0, lines: 0, pending_junk: 0, over: false, redline: 0 };
        assert!(b.check().is_ok());
        b.grid[0] = 11;
        assert!(b.check().is_err());
        b.grid = vec![0; 10];
        assert!(b.check().is_err());
        assert!(BoardEvent::Junk { rows: 0 }.check().is_err());
        assert!(BoardEvent::Junk { rows: 99 }.check().is_err());
        assert!(BoardEvent::Freeze { secs: f64::NAN }.check().is_err());
        assert!(BoardEvent::Rush { secs: 100.0 }.check().is_err());
        assert!(BoardEvent::SkillFired { skill: "laser".into(), power: 1.0 }.check().is_err());
        assert!(BoardEvent::SkillFired { skill: "bomb".into(), power: 9.0 }.check().is_err());
    }
}
