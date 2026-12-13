//! The 1 vs 1 match protocol: JSON text messages over the WebSocket at /v1/match/ws.
//! Every message is {"type": "<snake_case name>", "payload": {...}} ("payload" is left
//! out for messages without one). The game's side is tetris_coliseum godot/match.gd.
//!
//! Client -> server
//!   join_queue    {protocol_version, deck: {version: 1, skins: [9 look ids]}}
//!   resume        {room_id, token, got}: (3) instead of join_queue, back into a running match
//!                 after a lost connection; got = the last server seq the game read
//!   piece_locked  BoardState: after every piece locks, and when junk arrives or the board tops out
//!   event         BoardEvent: an effect on the opponent (junk, freeze, rush) or a skill that fired
//!   placed        (4) Placement {n, x, y, rot, drop, t, applied}: a piece locked (sim::board).
//!                 Sent before that frame's events and board; the room replays it (shadow.rs)
//!   topped_out    {score}: the board is out; its score is final
//!   leave         {}: give up (a loss)
//! Server -> client
//!   queued        {bots}: waiting for an opponent (a bot when `bots`)
//!   match_start   {room_id, seed (u64 as a decimal string), start_in, you, opponent, rules,
//!                 resume (3)}: resume is this seat's secret for `resume`;
//!                 play begins start_in real seconds later (the VS screen); until then the
//!                 room ignores everything but leaving
//!   opponent_board BoardState
//!   incoming      BoardEvent: apply it to your board (skill_fired: show it on theirs)
//!   match_end     {result: win|loss|draw, reason: score|timeout|disconnect, your_score, opponent_score,
//!                 trophies?: {change, total}}: trophies only when they were saved (a database
//!                 error leaves it out); older games ignore it, so no new protocol version
//!   error         {code, message}: message is for the player; the server closes after some codes
//!   resumed       {got} (3): back in the match; got = the last client seq the room read. The
//!                 game sends again what came after it (events, topped_out, its latest board).
//!                 Then the room sends what the game missed: every incoming and match_end
//!                 after the game's got, and the latest opponent_board.
//!   opponent_away {secs} (3): the opponent's connection dropped; they have secs to come back
//!   opponent_back (3)
//!   alive         (3): sent when the server sent nothing else for 2 s, so the game can tell
//!                 a dead connection (Godot can't see WebSocket pings)
//!
//! Protocol 3 adds `seq` (1, 2, ...) next to type and payload: on the room's messages to the
//! game, and on the game's piece_locked, event and topped_out. Each side skips a seq it
//! already read. When a protocol 3 player's connection drops during play, the room waits
//! RECONNECT_SECS for a `resume` before it counts as a loss. Protocol 2 players get none of
//! this (no seq, resume, alive, opponent_away/back); their drop is a loss at once. The server
//! speaks the current protocol and the ones before it back to OLDEST_PROTOCOL, and they can
//! meet in one match. Protocol 4 is protocol 3 plus `placed`. Protocol 5 has the same
//! messages with new rules (sim::Board::legacy is off): Freeze holds the player's own piece
//! and is never sent; rushes and mirrors stack. A protocol 4 player in the same match
//! still sends freezes, and a protocol 5 game still applies them.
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
    board::{Effect, Placement, Skill, GARBAGE, H, W},
    Outcome,
};

/// 2: match_start has start_in. A version 1 game would play through the countdown, with
/// its pieces dropped, so it is asked to update.
/// 3: seq, resume, alive, opponent_away/back (reconnecting).
/// 4: `placed`, each lock, for the server to replay.
/// 5: Freeze is defense (holds your own piece); rushes and mirrors stack.
pub const PROTOCOL_VERSION: u32 = 5;
/// The oldest version still accepted: at least the one before, so the server can be deployed
/// before the game reaches players. 2 until a protocol 3+ game is out: that's what players
/// have (2026-12).
pub const OLDEST_PROTOCOL: u32 = 2;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ClientMsg {
    JoinQueue { protocol_version: u32, deck: DeckData },
    PieceLocked(BoardState),
    Event(BoardEvent),
    Placed(Placement),
    ToppedOut { score: i64 },
    Leave,
    Resume { room_id: String, token: String, got: u64 },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ServerMsg {
    Queued { bots: bool },
    MatchStart {
        room_id: String,
        seed: String,
        start_in: f64,
        you: PlayerInfo,
        opponent: PlayerInfo,
        rules: Rules,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<String>,
    },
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
    Resumed { got: u64 },
    OpponentAway { secs: f64 },
    OpponentBack,
    Alive,
}

/// A message to the game as text: with its seq when it has one (0: none).
pub fn to_text(seq: u64, m: &ServerMsg) -> String {
    if seq == 0 {
        return serde_json::to_string(m).expect("messages serialize");
    }
    let mut v = serde_json::to_value(m).expect("messages serialize");
    v["seq"] = seq.into();
    v.to_string()
}

/// A message from the game and its seq (0: none).
pub fn from_text(text: &str) -> Result<(u64, ClientMsg), serde_json::Error> {
    let mut v: serde_json::Value = serde_json::from_str(text)?;
    let seq = v.as_object_mut().and_then(|o| o.remove("seq")).and_then(|s| s.as_u64()).unwrap_or(0);
    Ok((seq, serde_json::from_value(v)?))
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
    /// (3) Real seconds a dropped player has to come back (0: a drop is a loss at once).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnect_secs: Option<f64>,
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
        let placed: ClientMsg = serde_json::from_value(json!({"type": "placed", "payload": {
            "n": 3, "x": 4, "y": 15, "rot": 1, "drop": 12, "t": 2.5, "applied": 0}}))
        .unwrap();
        assert!(matches!(placed, ClientMsg::Placed(ref p) if p.n == 3 && p.drop == 12 && p.t == 2.5));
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
            rules: Rules { gem_passives: false, max_secs: 600.0, speed: 1.0, reconnect_secs: None },
            resume: None,
        };
        let v = serde_json::to_value(&start).unwrap();
        // A protocol 2 game gets exactly what it always did.
        let keys: Vec<&String> = v["payload"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["opponent", "room_id", "rules", "seed", "start_in", "you"]);
        assert_eq!(v["payload"]["rules"], json!({"gem_passives": false, "max_secs": 600.0, "speed": 1.0}));
        assert!(v.get("seq").is_none());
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
        let text: serde_json::Value = serde_json::from_str(&to_text(7, &inc)).unwrap();
        assert_eq!(text, json!({"type": "incoming", "payload": {"kind": "junk", "rows": 2}, "seq": 7}));
        assert_eq!(to_text(0, &inc), serde_json::to_string(&inc).unwrap(), "no seq for protocol 2");
        assert_eq!(serde_json::to_value(ServerMsg::Alive).unwrap(), json!({"type": "alive"}));
        assert_eq!(serde_json::to_value(ServerMsg::OpponentBack).unwrap(), json!({"type": "opponent_back"}));
        assert_eq!(
            serde_json::to_value(ServerMsg::OpponentAway { secs: 20.0 }).unwrap(),
            json!({"type": "opponent_away", "payload": {"secs": 20.0}})
        );
        assert_eq!(serde_json::to_value(ServerMsg::Resumed { got: 3 }).unwrap(), json!({"type": "resumed", "payload": {"got": 3}}));
    }

    #[test]
    fn reads_seq_and_resume() {
        let (seq, m) = from_text(r#"{"type": "topped_out", "payload": {"score": 5}, "seq": 12}"#).unwrap();
        assert!(seq == 12 && matches!(m, ClientMsg::ToppedOut { score: 5 }));
        let (seq, m) = from_text(r#"{"type": "leave"}"#).unwrap();
        assert!(seq == 0 && matches!(m, ClientMsg::Leave));
        let (_, m) = from_text(r#"{"type": "resume", "payload": {"room_id": "r", "token": "t", "got": 4}}"#).unwrap();
        assert!(matches!(m, ClientMsg::Resume { ref room_id, got: 4, .. } if room_id == "r"));
        assert!(from_text("[1]").is_err());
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
