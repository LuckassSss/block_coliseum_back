//! A match room: one task per match. It passes each player's board and effects to the
//! other, plays the bot's board when one side is a bot, and decides the result with
//! the online win rule (`sim::outcome`). Play begins `start_in` seconds after match_start;
//! until then only leaving counts. Each player's board runs on their phone; a referee
//! (referee.rs) holds what they report to what a real game could send.
//!
//! Reconnecting (protocol 3): when a player's connection drops during play, their side is
//! away for `reconnect_secs` (the opponent gets opponent_away) and a new connection can
//! `resume` with the seat's token: the room replays what they missed, then play goes on.
//! Time running out is a loss by disconnect, as is a drop during the countdown, any drop of
//! a protocol 2 player, and `leave`. A finished room stays for END_LINGER, so a player who
//! comes back just after the end still gets match_end.
//!
//! Protocol 4 players also report each lock; a shadow board (shadow.rs) replays them and
//! logs where the player's reports differ. It doesn't change the match yet.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};
use uuid::Uuid;

use super::{
    protocol::{BoardEvent, BoardState, ClientMsg, EndReason, PlayerInfo, Rules, ServerMsg},
    referee::{Referee, Verdict},
    shadow::Shadow,
    stats::{Playing, Stats},
    Config, Inbox, Out, Recorder, Seat,
};
use crate::sim::{
    board::{Board, Passive},
    bot::Bot,
    outcome, Deck, Outcome,
};

/// The bot's board plays in steps of this much real time (times the speed).
const TICK: Duration = Duration::from_millis(16);
/// Steps the bot's board may take in one go to catch up after the server was busy.
const MOST_BOT_STEPS: u32 = 8;
/// How long match_end waits for a result to be saved.
const RECORD_WAIT: Duration = Duration::from_secs(5);
/// How long an effect waits for what pays for it (the rest of its frame's messages).
const HOLD: Duration = Duration::from_secs(2);
/// Effects one player may have waiting at once.
const MOST_HELD: usize = 64;
/// How long a finished room still answers `resume` (with match_end).
const END_LINGER: Duration = Duration::from_secs(60);

/// Tests: each finished room's shadow summaries, by room id.
#[cfg(test)]
pub static SHADOWS: Mutex<Vec<(String, Vec<String>)>> = Mutex::new(Vec::new());

/// Running rooms by id (how to reach each one for a `resume`), and the server's stats.
#[derive(Clone, Default)]
pub struct Rooms {
    map: Arc<Mutex<HashMap<String, mpsc::Sender<Control>>>>,
    pub stats: Arc<Stats>,
}

impl Rooms {
    pub fn get(&self, id: &str) -> Option<mpsc::Sender<Control>> {
        self.map.lock().unwrap().get(id).cloned()
    }

    /// Tells every room to stop: the server is restarting. Rooms still playing end
    /// without a result; finished ones stop waiting for late resumes.
    pub fn stop_all(&self) {
        for room in self.map.lock().unwrap().values() {
            let _ = room.try_send(Control::Stop);
        }
    }
}

/// A message to a running room from outside it.
pub enum Control {
    /// A new connection with this seat's resume token takes the seat back. `reply` says
    /// whether it did.
    Rejoin { token: String, got: u64, out: mpsc::Sender<Out>, inbox: Inbox, reply: oneshot::Sender<bool> },
    /// The server is restarting: end the match now, with no result for anyone.
    Stop,
}

/// The server's player: a board and the bot that plays it.
struct Robot {
    board: Board,
    bot: Bot,
    /// What the human last saw of the board, to send it again only when it changed.
    shown: (i32, bool, i32, i64),
}

enum Driver {
    Human(mpsc::Sender<Out>),
    Bot(Box<Robot>),
}

struct Side {
    info: PlayerInfo,
    driver: Driver,
    record: Option<Recorder>,
    score: i64,
    over: bool,
    redline: i32,
    /// A player's referee (None for the bot), and their effects waiting to be paid for.
    referee: Option<Referee>,
    held: Vec<(Instant, BoardEvent)>,
    /// Protocol 4: the player's board, replayed from their locks.
    shadow: Option<Shadow>,
    /// The game's protocol version (0 for the bot).
    protocol: u32,
    /// Protocol 3: the seat's secret for `resume`.
    token: Option<String>,
    /// Which connection the room listens to: messages from an older one are ignored.
    connection: u32,
    /// The last seq sent to this player, and the last one read from them.
    sent: u64,
    read: u64,
    /// What a returning player needs again: every incoming and match_end, and the latest
    /// opponent board, with their seqs.
    log: Vec<(u64, ServerMsg)>,
    last_board: Option<(u64, ServerMsg)>,
    /// Away: when their time to come back runs out.
    away: Option<Instant>,
}

impl Side {
    fn new(info: PlayerInfo, driver: Driver) -> Side {
        Side {
            info,
            driver,
            record: None,
            score: 0,
            over: false,
            redline: 0,
            referee: None,
            held: Vec::new(),
            shadow: None,
            protocol: 0,
            token: None,
            connection: 0,
            sent: 0,
            read: 0,
            log: Vec::new(),
            last_board: None,
            away: None,
        }
    }

    fn resumable(&self) -> bool {
        self.protocol >= 3
    }

    /// Sends a room message; protocol 3 players get it numbered, and keep it for a resume.
    fn send(&mut self, m: ServerMsg) {
        let Driver::Human(out) = &self.driver else {
            return;
        };
        if self.protocol < 3 {
            if !matches!(m, ServerMsg::OpponentAway { .. } | ServerMsg::OpponentBack) {
                let _ = out.try_send((0, m)); // a gone player is noticed through their inbox closing
            }
            return;
        }
        self.sent += 1;
        let seq = self.sent;
        match &m {
            ServerMsg::Incoming(_) | ServerMsg::MatchEnd { .. } => self.log.push((seq, m.clone())),
            ServerMsg::OpponentBoard(_) => self.last_board = Some((seq, m.clone())),
            _ => {}
        }
        let _ = out.try_send((seq, m));
    }

    /// A returning player's new connection: `resumed`, then what they missed after `got`.
    fn rejoin(&mut self, got: u64, out: mpsc::Sender<Out>) {
        let _ = out.try_send((0, ServerMsg::Resumed { got: self.read }));
        let mut missed: Vec<&(u64, ServerMsg)> = self.log.iter().filter(|(seq, _)| *seq > got).collect();
        if let Some(b) = self.last_board.as_ref().filter(|(seq, _)| *seq > got) {
            missed.push(b);
            missed.sort_by_key(|(seq, _)| *seq);
        }
        for (seq, m) in missed {
            let _ = out.try_send((*seq, m.clone()));
        }
        self.driver = Driver::Human(out);
        self.away = None;
    }
}

/// Forwards one connection's messages into the room, tagged with the side and connection;
/// None when it closes.
type FromPlayers = mpsc::Sender<(usize, u32, Option<(u64, ClientMsg)>)>;

fn listen(tx: FromPlayers, i: usize, connection: u32, mut inbox: Inbox) {
    tokio::spawn(async move {
        while let Some(m) = inbox.recv().await {
            if tx.send((i, connection, Some(m))).await.is_err() {
                return;
            }
        }
        let _ = tx.send((i, connection, None)).await; // the connection closed
    });
}

/// Who plays the second seat.
pub enum Opponent {
    Player(Seat),
    /// The server's bot, playing like this campaign stage (1..50).
    Bot(u32),
}

/// Starts a match between `a` and `b`.
pub fn start(cfg: Config, rooms: Rooms, a: Seat, b: Opponent) {
    tokio::spawn(run(cfg, rooms, a, b));
}

async fn run(cfg: Config, rooms: Rooms, a: Seat, b: Opponent) {
    let room_id = Uuid::new_v4().to_string();
    let seed = rand::random::<u64>() >> 1; // under 2^63, so the game's signed ints hold it as is
    let (tx, mut rx) = mpsc::channel(256);
    let (control_tx, mut control) = mpsc::channel::<Control>(8);
    rooms.map.lock().unwrap().insert(room_id.clone(), control_tx);
    let playing = Playing::new(rooms.stats.clone(), matches!(b, Opponent::Bot(_)));

    let mut sides = Vec::new();
    // A bot plays by the rules of the game it meets (`Board::legacy`).
    let legacy = a.protocol < 5;
    for (i, seat) in [Opponent::Player(a), b].into_iter().enumerate() {
        match seat {
            Opponent::Player(seat) => {
                listen(tx.clone(), i, 0, seat.inbox);
                let mut side = Side::new(
                    PlayerInfo { name: seat.name, is_bot: false, deck: seat.deck_data },
                    Driver::Human(seat.out),
                );
                side.record = seat.record;
                let mut referee = Referee::new(&seat.deck, cfg.gem_passives);
                referee.legacy = seat.protocol < 5;
                side.referee = Some(referee);
                side.protocol = seat.protocol;
                if seat.protocol >= 3 {
                    side.token = Some(hex::encode(rand::random::<[u8; 16]>()));
                }
                if seat.protocol >= 4 {
                    side.shadow = Some(Shadow::new(&room_id, i, seed, &seat.deck, cfg.gem_passives, seat.protocol));
                }
                sides.push(side);
            }
            Opponent::Bot(stage) => {
                let deck = Deck::bot();
                let mut board = Board::new(seed);
                board.set_loadout(deck.skills, deck.passives);
                board.passives = cfg.gem_passives;
                board.legacy = legacy;
                sides.push(Side::new(
                    PlayerInfo {
                        name: format!("Stage {stage} Bot"),
                        is_bot: true,
                        deck: super::protocol::DeckData { version: 1, skins: deck.looks },
                    },
                    Driver::Bot(Box::new(Robot {
                        board,
                        bot: Bot::for_stage(stage, rand::random()),
                        shown: (-1, false, -1, -1),
                    })),
                ));
            }
        }
    }
    tracing::info!(room = %room_id, bot = sides[1].info.is_bot, "match started");

    for i in 0..2 {
        let rules = Rules {
            gem_passives: cfg.gem_passives,
            max_secs: cfg.max_secs,
            speed: cfg.speed,
            reconnect_secs: sides[i].resumable().then_some(cfg.reconnect_secs),
        };
        let m = ServerMsg::MatchStart {
            room_id: room_id.clone(),
            seed: seed.to_string(),
            start_in: cfg.start_in,
            you: sides[i].info.clone(),
            opponent: sides[1 - i].info.clone(),
            rules,
            resume: sides[i].token.clone(),
        };
        sides[i].send(m);
    }

    // The countdown (VS screens): no game time, no bot, and players' boards are not sent on.
    // Then game time is real time since play began, times the speed: the clock, not a count
    // of ticks, so a busy server doesn't slow the match down.
    let play_at = Instant::now() + Duration::from_secs_f64(cfg.start_in);
    let end_at = play_at + Duration::from_secs_f64(cfg.max_secs / cfg.speed);
    let game_time = |now: Instant| now.saturating_duration_since(play_at).as_secs_f64() * cfg.speed;
    // Only the bot needs ticks: its board plays in fixed steps until it catches up with the
    // clock. A room of two players wakes only for what is due (time up, a player's time to
    // come back, an effect that waited too long).
    let bot = (0..2).find(|&i| matches!(sides[i].driver, Driver::Bot(_)));
    let dt = TICK.as_secs_f64() * cfg.speed;
    let mut bot_time = 0.0;
    let mut next_tick = play_at;
    // A loss for side `i`, from side 0's view.
    let lost = |i: usize| if i == 0 { Outcome::Loss } else { Outcome::Win };
    // None: stopped by a restart.
    let ended = 'play: loop {
        let mut wake = end_at;
        if bot.is_some() {
            wake = wake.min(next_tick);
        }
        for side in &sides {
            wake = side.away.into_iter().chain(side.held.first().map(|(since, _)| *since + HOLD)).fold(wake, Instant::min);
        }
        tokio::select! {
            _ = tokio::time::sleep_until(wake) => {
                let now = Instant::now();
                for i in 0..2 {
                    if sides[i].away.is_some_and(|until| now >= until) {
                        tracing::info!(room = %room_id, side = i, "player didn't come back");
                        break 'play Some((lost(i), EndReason::Disconnect));
                    }
                    expire(&room_id, &mut sides[i], i);
                }
                if let Some(b) = bot.filter(|_| now >= play_at) {
                    let t = game_time(now);
                    let mut steps = 0;
                    while bot_time + dt <= t + 1e-9 && steps < MOST_BOT_STEPS {
                        step_bot(&mut sides, b, dt);
                        bot_time += dt;
                        steps += 1;
                    }
                    next_tick = now + TICK;
                }
            }
            Some(c) = control.recv() => {
                let Control::Rejoin { token, got, out, inbox, reply } = c else {
                    break None; // Control::Stop
                };
                let Some(i) = (0..2).find(|&i| sides[i].token.as_deref() == Some(token.as_str())) else {
                    let _ = reply.send(false);
                    continue;
                };
                sides[i].connection += 1;
                listen(tx.clone(), i, sides[i].connection, inbox);
                let was_away = sides[i].away.is_some();
                sides[i].rejoin(got, out);
                let _ = reply.send(true);
                if let Some(until) = sides[1 - i].away {
                    let secs = until.saturating_duration_since(Instant::now()).as_secs_f64();
                    sides[i].send(ServerMsg::OpponentAway { secs });
                }
                if was_away {
                    sides[1 - i].send(ServerMsg::OpponentBack);
                }
                tracing::info!(room = %room_id, side = i, "player came back");
            }
            msg = rx.recv() => {
                let Some((i, connection, msg)) = msg else {
                    break Some((Outcome::Draw, EndReason::Disconnect)); // can't happen: the room holds a sender
                };
                if connection != sides[i].connection {
                    continue; // an older connection of a player who came back
                }
                match msg {
                    Some((_, ClientMsg::Leave)) => break Some((lost(i), EndReason::Disconnect)),
                    None => {
                        let now = Instant::now();
                        if !sides[i].resumable() || cfg.reconnect_secs <= 0.0 || now < play_at {
                            break Some((lost(i), EndReason::Disconnect));
                        }
                        sides[i].away = Some(now + Duration::from_secs_f64(cfg.reconnect_secs));
                        sides[1 - i].send(ServerMsg::OpponentAway { secs: cfg.reconnect_secs });
                        tracing::info!(room = %room_id, side = i, "player away");
                    }
                    Some((seq, _)) if Instant::now() < play_at => {
                        sides[i].read = sides[i].read.max(seq); // too early: dropped
                    }
                    Some((seq, m)) => {
                        let t = game_time(Instant::now());
                        if seq > 0 {
                            if seq <= sides[i].read {
                                continue; // sent again after a resume, but already read
                            }
                            // A gap: boards the game didn't send again after a resume (it
                            // sends again everything but its older boards).
                            let missed = seq - sides[i].read - 1;
                            sides[i].read = seq;
                            if let Some(r) = sides[i].referee.as_mut().filter(|_| missed > 0) {
                                r.missed_boards(missed as i64, t);
                            }
                        }
                        from_player(&room_id, &mut sides, i, m, t, cfg.speed);
                    }
                }
            }
        }
        let time_up = Instant::now() >= end_at;
        if let Some(r) = outcome(sides[0].over, sides[0].score, sides[1].over, sides[1].score, time_up) {
            break Some((r, if time_up && !(sides[0].over && sides[1].over) { EndReason::Timeout } else { EndReason::Score }));
        }
    };
    let secs = game_time(Instant::now()).min(cfg.max_secs).round();
    let refused: Vec<u32> = sides.iter().map(|s| s.referee.as_ref().map_or(0, |r| r.refused.values().sum())).collect();
    let shadow: Vec<String> = sides.iter().map(|s| s.shadow.as_ref().map_or("-".into(), Shadow::summary)).collect();
    rooms.stats.ended(ended.map(|(_, reason)| reason), refused.iter().sum(), &shadow);

    let Some((result, reason)) = ended else {
        // Nothing is saved: the match didn't finish. Not numbered, like the connection's errors.
        for side in &sides {
            if let Driver::Human(out) = &side.driver {
                let _ = out.try_send((0, super::error("server_restarting", super::RESTARTING)));
            }
        }
        tracing::info!(room = %room_id, secs, ?refused, ?shadow, "match stopped: the server is restarting");
        rooms.map.lock().unwrap().remove(&room_id);
        return;
    };

    // Each player's result is saved first (a player who left too: leaving is a loss), so
    // match_end can carry their trophies. Both at once; a slow database only leaves them out.
    let save = |record: Option<Recorder>, r: Outcome| async move {
        match record {
            Some(save) => tokio::time::timeout(RECORD_WAIT, save(r)).await.ok().flatten(),
            None => None,
        }
    };
    let saved = tokio::join!(save(sides[0].record.take(), result), save(sides[1].record.take(), result.flip()));
    for (i, r, trophies) in [(0, result, saved.0), (1, result.flip(), saved.1)] {
        let your_score = sides[i].score;
        let opponent_score = sides[1 - i].score;
        sides[i].send(ServerMsg::MatchEnd { result: r, reason, your_score, opponent_score, trophies });
    }
    tracing::info!(room = %room_id, ?result, ?reason, secs, ?refused, ?shadow, "match ended");
    #[cfg(test)]
    SHADOWS.lock().unwrap().push((room_id.clone(), shadow));
    drop(playing); // a restart waits for playing rooms, not for late resumes


    // A player whose connection dropped near the end can still come back for match_end.
    if sides.iter().any(Side::resumable) {
        let mut inboxes = Vec::new(); // kept open: a closed inbox would end their connection early
        let until = Instant::now() + END_LINGER;
        // Control::Stop ends the wait too.
        while let Ok(Some(Control::Rejoin { token, got, out, inbox, reply })) =
            tokio::time::timeout_at(until, control.recv()).await
        {
            match (0..2).find(|&i| sides[i].token.as_deref() == Some(token.as_str())) {
                Some(i) => {
                    sides[i].rejoin(got, out);
                    inboxes.push(inbox);
                    let _ = reply.send(true);
                }
                None => {
                    let _ = reply.send(false);
                }
            }
        }
    }
    rooms.map.lock().unwrap().remove(&room_id);
}

/// One tick of the bot's board, if side `i` is a bot: its effects go to the other side.
fn step_bot(sides: &mut [Side], i: usize, dt: f64) {
    let other_redline = sides[1 - i].redline;
    let Driver::Bot(robot) = &mut sides[i].driver else {
        return;
    };
    let Robot { board, bot, shown } = robot.as_mut();
    board.remote_redline = other_redline;
    board.update(dt);
    bot.update(board, dt);
    let effects = std::mem::take(&mut board.outbox);
    let fired = std::mem::take(&mut board.fired);
    let now = (board.piece_id, board.over, board.pending_garbage, board.score);
    let state = (now != *shown).then(|| {
        *shown = now;
        BoardState {
            grid: board.colors(),
            score: board.score,
            lines: board.lines,
            pending_junk: board.pending_garbage,
            over: board.over,
            redline: board.passive(Passive::Redline),
        }
    });
    let (score, over, redline) = (board.score, board.over, board.passive(Passive::Redline));
    let me = &mut sides[i];
    me.score = score;
    me.over = over;
    me.redline = redline;
    let other = &mut sides[1 - i];
    for (skill, power) in fired {
        other.send(ServerMsg::Incoming(BoardEvent::SkillFired { skill: skill.name().into(), power }));
    }
    for e in effects {
        deliver(other, BoardEvent::from_effect(e));
    }
    if let Some(s) = state {
        other.send(ServerMsg::OpponentBoard(s));
    }
}

/// An effect for side `to`: a player gets it to apply (or show, for a skill fired), the
/// bot's board takes it at once.
fn deliver(to: &mut Side, e: BoardEvent) {
    match &mut to.driver {
        Driver::Human(_) => {
            if let (BoardEvent::Junk { rows }, Some(r)) = (&e, to.referee.as_mut()) {
                r.junk_arrived(*rows);
            }
            if let (Some(effect), Some(s)) = (e.effect(), to.shadow.as_mut()) {
                s.incoming(effect);
            }
            to.send(ServerMsg::Incoming(e));
        }
        Driver::Bot(robot) => {
            if let Some(effect) = e.effect() {
                robot.board.apply(effect);
            }
        }
    }
}

/// A message from player `i` at game time `t` (the most game time their board can have
/// run), after its referee's say. Their shadow board, if any, sees it first.
fn from_player(room: &str, sides: &mut [Side], i: usize, m: ClientMsg, t: f64, speed: f64) {
    if sides[i].over {
        return; // a board that already topped out keeps its final score
    }
    if let Some(s) = sides[i].shadow.as_mut() {
        match &m {
            ClientMsg::Placed(p) => s.placed(p, t, speed),
            ClientMsg::Event(e) => {
                if let Some(effect) = e.effect() {
                    s.event(effect);
                }
            }
            ClientMsg::PieceLocked(b) => s.report(b.score, b.lines, b.over),
            ClientMsg::ToppedOut { .. } => s.topped_out(),
            _ => {}
        }
    }
    let Some(referee) = sides[i].referee.as_mut() else {
        return;
    };
    match m {
        ClientMsg::PieceLocked(state) => match referee.board(state, t) {
            Ok((state, held)) => {
                if let Some(why) = held {
                    refuse(room, &mut sides[i], i, why);
                }
                sides[i].score = state.score;
                sides[i].redline = state.redline;
                sides[i].over = state.over;
                sides[1 - i].send(ServerMsg::OpponentBoard(state));
            }
            Err(why) => refuse(room, &mut sides[i], i, why),
        },
        ClientMsg::Event(e) => match referee.event(&e, t) {
            Verdict::Send => deliver(&mut sides[1 - i], e),
            Verdict::Wait if sides[i].held.len() >= MOST_HELD => refuse(room, &mut sides[i], i, "too many effects waiting"),
            Verdict::Wait => sides[i].held.push((tokio::time::Instant::now(), e)),
            Verdict::Refuse(why) => refuse(room, &mut sides[i], i, why),
        },
        ClientMsg::ToppedOut { score } => {
            // The final score is the last board's: the game sends that board just before.
            let last = referee.score();
            sides[i].score = last;
            sides[i].over = true;
            if score != last {
                refuse(room, &mut sides[i], i, "topped_out score");
            }
        }
        ClientMsg::Placed(_) | ClientMsg::JoinQueue { .. } | ClientMsg::Leave | ClientMsg::Resume { .. } => {}
    }
    release(room, sides, i, t);
}

/// Sends on player `i`'s waiting effects that are paid for now, in order.
fn release(room: &str, sides: &mut [Side], i: usize, t: f64) {
    let held = std::mem::take(&mut sides[i].held);
    for (since, e) in held {
        if sides[i].over {
            return; // a board that topped out sends nothing more
        }
        let referee = sides[i].referee.as_mut().expect("players have a referee");
        match referee.event(&e, t) {
            Verdict::Send => deliver(&mut sides[1 - i], e),
            Verdict::Wait => sides[i].held.push((since, e)),
            Verdict::Refuse(why) => refuse(room, &mut sides[i], i, why),
        }
    }
}

/// Drops effects that waited too long: nothing paid for them.
fn expire(room: &str, side: &mut Side, i: usize) {
    let now = tokio::time::Instant::now();
    let before = side.held.len();
    side.held.retain(|(since, _)| now.duration_since(*since) < HOLD);
    for _ in side.held.len()..before {
        refuse(room, side, i, "effect not paid for");
    }
}

/// Counts a refused (or held back) message; the first of each kind is logged. Never the login.
fn refuse(room: &str, side: &mut Side, i: usize, why: &'static str) {
    if let Some(r) = side.referee.as_mut() {
        if r.note(why) {
            tracing::warn!(room, side = i, why, "refused a player's message");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{protocol::DeckData, Lobby};
    use super::*;
    use crate::play::protocol::TrophyChange;
    use crate::sim::board::Effect;

    /// A seat as the connection makes it, for a game of this protocol version.
    fn raw_seat(name: &str, protocol: u32) -> (Seat, mpsc::Sender<(u64, ClientMsg)>, mpsc::Receiver<Out>) {
        let (out_tx, out_rx) = mpsc::channel(4096);
        let (in_tx, in_rx) = mpsc::channel(256);
        let deck = Deck::bot(); // every skill once
        let seat = Seat {
            name: name.into(),
            deck_data: DeckData { version: 1, skins: deck.looks.clone() },
            deck,
            protocol,
            trophies: 0,
            out: out_tx,
            inbox: in_rx,
            record: None,
        };
        (seat, in_tx, out_rx)
    }

    /// A protocol 2 seat (no seq), with plain message channels.
    fn seat(name: &str) -> (Seat, mpsc::Sender<ClientMsg>, mpsc::Receiver<ServerMsg>) {
        let (seat, raw_in, mut raw_out) = raw_seat(name, 2);
        let (in_tx, mut in_rx) = mpsc::channel::<ClientMsg>(256);
        tokio::spawn(async move {
            while let Some(m) = in_rx.recv().await {
                if raw_in.send((0, m)).await.is_err() {
                    return;
                }
            }
        });
        let (out_tx, out_rx) = mpsc::channel(4096);
        tokio::spawn(async move {
            while let Some((seq, m)) = raw_out.recv().await {
                assert_eq!(seq, 0, "protocol 2 messages have no seq");
                if out_tx.send(m).await.is_err() {
                    return;
                }
            }
        });
        (seat, in_tx, out_rx)
    }

    fn fast() -> Config {
        Config { speed: 8.0, bot_fill: Duration::ZERO, start_in: 0.0, ..Config::default() }
    }

    /// Reads messages until match_end, returning it and how many opponent boards came.
    async fn until_end(rx: &mut mpsc::Receiver<ServerMsg>) -> (ServerMsg, usize, usize) {
        let (mut boards, mut skills) = (0, 0);
        loop {
            match rx.recv().await.expect("the room ends with match_end") {
                m @ ServerMsg::MatchEnd { .. } => return (m, boards, skills),
                ServerMsg::OpponentBoard(b) => {
                    assert!(b.check().is_ok());
                    boards += 1;
                }
                ServerMsg::Incoming(BoardEvent::SkillFired { .. }) => skills += 1,
                _ => {}
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bot_match_from_the_queue() {
        let lobby = Lobby::new(fast());
        let (s, to_room, mut rx) = seat("ann");
        lobby.join(s);
        assert!(matches!(rx.recv().await, Some(ServerMsg::Queued { bots: true })));
        let Some(ServerMsg::MatchStart { seed, you, opponent, rules, .. }) = rx.recv().await else {
            panic!("match_start")
        };
        assert!(seed.parse::<u64>().unwrap() < 1 << 63);
        assert_eq!(you.name, "ann");
        assert!(opponent.is_bot && opponent.deck.skins.len() == 9);
        assert!(!rules.gem_passives && rules.speed == 8.0);
        // Junk for the bot, then top out with no score: the bot wins once it scores at all.
        to_room.send(ClientMsg::Event(BoardEvent::Junk { rows: 4 })).await.unwrap();
        to_room.send(ClientMsg::ToppedOut { score: 0 }).await.unwrap();
        let (end, boards, _) = until_end(&mut rx).await;
        assert!(boards > 0, "the bot's board was shown");
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Loss, reason: EndReason::Score, your_score: 0, .. }));
    }

    /// A protocol 2 seat with these trophies.
    fn ranked(name: &str, trophies: i64) -> (Seat, mpsc::Sender<ClientMsg>, mpsc::Receiver<ServerMsg>) {
        let (mut s, to_room, rx) = seat(name);
        s.trophies = trophies;
        (s, to_room, rx)
    }

    /// The opponent's name from match_start, and when it came.
    async fn opponent(rx: &mut mpsc::Receiver<ServerMsg>) -> (String, Instant) {
        loop {
            match rx.recv().await {
                Some(ServerMsg::Queued { .. }) => {}
                Some(ServerMsg::MatchStart { opponent, .. }) => return (opponent.name, Instant::now()),
                m => panic!("expected match_start, got {m:?}"),
            }
        }
    }

    /// The closest trophies pair first; who is left gets a bot of their trophies' stage
    /// after bot_fill.
    #[tokio::test(start_paused = true)]
    async fn the_queue_pairs_the_closest_trophies() {
        let lobby = Lobby::new(Config { bot_fill: Duration::from_secs(8), ..fast() });
        let t0 = Instant::now();
        let (a, _a_in, mut ann) = ranked("ann", 100);
        let (b, _b_in, mut bob) = ranked("bob", 250);
        let (c, _c_in, mut cat) = ranked("cat", 290);
        lobby.join(a);
        lobby.join(b);
        lobby.join(c);
        let (bob_met, at) = opponent(&mut bob).await;
        assert_eq!((bob_met.as_str(), opponent(&mut cat).await.0.as_str()), ("cat", "bob"), "40 apart, not 150 or 190");
        assert!(at - t0 < Duration::from_millis(100), "at once: {:?}", at - t0);
        assert_eq!(lobby.queued(), 1, "ann waits");
        let (ann_met, at) = opponent(&mut ann).await;
        assert_eq!(ann_met, "Stage 10 Bot", "100 trophies");
        assert!(at - t0 >= Duration::from_secs(8) && at - t0 < Duration::from_millis(8600), "after bot_fill: {:?}", at - t0);
        let s = lobby.rooms.stats.take(lobby.queued());
        assert_eq!((s.queued, s.started, s.bot_rooms, s.pvp_rooms), (0, 2, 1, 1));
        assert!((2.6..2.9).contains(&s.wait_s), "(0 + 0 + 8) / 3: {}", s.wait_s);
        assert!(!lobby.queue.lock().unwrap().matching, "the matchmaker stops when nobody waits");
    }

    /// Players far apart pair once the window has widened enough: 200 + 25 a second.
    #[tokio::test(start_paused = true)]
    async fn far_trophies_pair_once_the_window_is_wide_enough() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let t0 = Instant::now();
        let (a, _a_in, mut ann) = ranked("ann", 0);
        let (b, _b_in, mut bob) = ranked("bob", 500);
        lobby.join(a);
        lobby.join(b);
        let (met, at) = opponent(&mut ann).await;
        assert_eq!((met.as_str(), opponent(&mut bob).await.0.as_str()), ("bob", "ann"));
        assert!(at - t0 >= Duration::from_secs(12) && at - t0 < Duration::from_millis(12600), "500 apart: 12 s, {:?}", at - t0);
    }

    /// With bot_fill 0 a bot comes at once, but a waiting player still comes first; the
    /// bot's stage follows trophies.
    #[tokio::test(start_paused = true)]
    async fn bots_follow_trophies_but_players_come_first() {
        let lobby = Lobby::new(fast());
        let (a, _a_in, mut ann) = ranked("ann", 0);
        let (b, _b_in, bob) = ranked("bob", 0);
        lobby.join(a);
        lobby.join(b);
        assert_eq!(opponent(&mut ann).await.0, "bob");
        for (trophies, bot) in [(0, "Stage 5 Bot"), (350, "Stage 20 Bot"), (650, "Stage 30 Bot")] {
            let (s, _in, mut rx) = ranked("cat", trophies);
            lobby.join(s);
            assert_eq!(opponent(&mut rx).await.0, bot, "{trophies} trophies");
        }
        drop(bob);
    }

    /// A player whose connection closed while waiting is skipped.
    #[tokio::test(start_paused = true)]
    async fn the_queue_skips_closed_connections() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (gone, _gone_in, gone_rx) = raw_seat("ann", 3);
        lobby.join(gone);
        drop(gone_rx);
        assert_eq!(lobby.queued(), 0);
        let (b, _b_in, mut bob) = ranked("bob", 0);
        let (c, _c_in, mut cat) = ranked("cat", 0);
        lobby.join(b);
        lobby.join(c);
        assert_eq!((opponent(&mut bob).await.0.as_str(), opponent(&mut cat).await.0.as_str()), ("cat", "bob"));
        assert!(lobby.queue.lock().unwrap().seats.is_empty());
    }

    /// A board with one block more than an empty one, and this score.
    fn one_lock(score: i64) -> BoardState {
        let mut grid = vec![0u8; 162];
        grid[161] = 10;
        BoardState { grid, score, lines: 0, pending_junk: 0, over: false, redline: 0 }
    }

    #[tokio::test(start_paused = true)]
    async fn an_impossible_score_doesnt_count() {
        let (s, to_room, mut rx) = seat("ann");
        start(Config { max_secs: 60.0, ..fast() }, Rooms::default(), s, Opponent::Bot(10));
        let state = BoardState { lines: 99, ..one_lock(1_000_000) };
        to_room.send(ClientMsg::PieceLocked(state)).await.unwrap();
        let (end, _, skills) = until_end(&mut rx).await;
        assert!(skills > 0, "the bot's skills were shown");
        let ServerMsg::MatchEnd { your_score, .. } = end else { unreachable!() };
        assert!(your_score < 1_000, "one lock can't score {your_score}");
    }

    /// The game's own play, as a phone sends it (main.gd `_online_step`): a stage-50 bot
    /// on our board. The referee lets all of it through, so the score that counts is the
    /// board's own.
    #[tokio::test(start_paused = true)]
    async fn a_real_game_keeps_its_score() {
        let cfg = Config { max_secs: 90.0, ..fast() };
        let (s, to_room, mut rx) = seat("ann");
        start(cfg.clone(), Rooms::default(), s, Opponent::Bot(10));
        let Some(ServerMsg::MatchStart { seed, .. }) = rx.recv().await else { panic!("match_start") };
        let mut board = Board::new(seed.parse().unwrap());
        board.passives = false;
        let mut bot = Bot::for_stage(50, 7);
        let mut shown = (-1, false, -1, -1);
        let mut sent_scores = Vec::new();
        let dt = TICK.as_secs_f64() * cfg.speed;
        let end = 'play: loop {
            tokio::time::sleep(TICK).await;
            while let Ok(m) = rx.try_recv() {
                match m {
                    ServerMsg::Incoming(e) => {
                        if let Some(effect) = e.effect() {
                            board.apply(effect);
                        }
                    }
                    m @ ServerMsg::MatchEnd { .. } => break 'play m,
                    _ => {}
                }
            }
            board.update(dt);
            bot.update(&mut board, dt);
            for e in board.outbox.drain(..) {
                to_room.send(ClientMsg::Event(BoardEvent::from_effect(e))).await.unwrap();
            }
            for (skill, power) in board.fired.drain(..) {
                to_room.send(ClientMsg::Event(BoardEvent::SkillFired { skill: skill.name().into(), power })).await.unwrap();
            }
            let now = (board.piece_id, board.over, board.pending_garbage, board.score);
            if now != shown {
                shown = now;
                let state = BoardState {
                    grid: board.colors(),
                    score: board.score,
                    lines: board.lines,
                    pending_junk: board.pending_garbage,
                    over: board.over,
                    redline: board.passive(Passive::Redline),
                };
                sent_scores.push(state.score);
                to_room.send(ClientMsg::PieceLocked(state)).await.unwrap();
                if board.over {
                    to_room.send(ClientMsg::ToppedOut { score: board.score }).await.unwrap();
                }
            }
        };
        let ServerMsg::MatchEnd { your_score, .. } = end else { unreachable!() };
        // The board may score once more before match_end reaches it: the room counts what
        // it had read, as the board reported it (not held back).
        assert!(your_score > 0);
        assert!(sent_scores.iter().rev().take(3).any(|&s| s == your_score), "the board's score counted: {your_score}, sent {:?}", &sent_scores[sent_scores.len().saturating_sub(3)..]);
    }

    /// Junk no cleared lines paid for never reaches the opponent.
    #[tokio::test(start_paused = true)]
    async fn unpaid_junk_never_arrives() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (a, to_a, mut rx_a) = seat("ann");
        let (b, to_b, mut rx_b) = seat("bob");
        lobby.join(a);
        lobby.join(b);
        for _ in 0..30 {
            to_a.send(ClientMsg::Event(BoardEvent::Junk { rows: 18 })).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        to_a.send(ClientMsg::ToppedOut { score: 0 }).await.unwrap();
        to_b.send(ClientMsg::ToppedOut { score: 0 }).await.unwrap();
        loop {
            match rx_b.recv().await.expect("match_end") {
                ServerMsg::MatchEnd { .. } => break,
                ServerMsg::Incoming(e) => panic!("bob got {e:?}"),
                _ => {}
            }
        }
        let _ = until_end(&mut rx_a).await;
    }

    #[tokio::test(start_paused = true)]
    async fn leaving_is_a_loss() {
        let (s, to_room, mut rx) = seat("ann");
        start(fast(), Rooms::default(), s, Opponent::Bot(10));
        to_room.send(ClientMsg::Leave).await.unwrap();
        let (end, _, _) = until_end(&mut rx).await;
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Loss, reason: EndReason::Disconnect, .. }));
    }

    /// Results are saved for both players, the one who left too, and match_end carries
    /// the trophies.
    #[tokio::test(start_paused = true)]
    async fn results_are_saved_even_for_a_player_who_left() {
        let saved = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = |name: &'static str| -> Recorder {
            let saved = saved.clone();
            Box::new(move |r| {
                saved.lock().unwrap().push((name, r));
                Box::pin(async move { Some(TrophyChange { change: if r == Outcome::Win { 30 } else { -20 }, total: 100 }) })
            })
        };
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (mut a, to_a, mut rx_a) = seat("ann");
        let (mut b, _to_b, mut rx_b) = seat("bob");
        a.record = Some(recorder("ann"));
        b.record = Some(recorder("bob"));
        lobby.join(a);
        lobby.join(b);
        assert_eq!(opponent(&mut rx_a).await.0, "bob");
        drop(to_a); // ann closed the game mid-match
        drop(rx_a);
        let (end, _, _) = until_end(&mut rx_b).await;
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, trophies: Some(TrophyChange { change: 30, total: 100 }), .. }));
        assert_eq!(*saved.lock().unwrap(), [("ann", Outcome::Loss), ("bob", Outcome::Win)]);
    }

    #[tokio::test(start_paused = true)]
    async fn two_players_without_bots() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (a, to_a, mut rx_a) = seat("ann");
        let (b, to_b, mut rx_b) = seat("bob");
        lobby.join(a);
        lobby.join(b);
        let mut seeds = Vec::new();
        for (rx, me, them) in [(&mut rx_a, "ann", "bob"), (&mut rx_b, "bob", "ann")] {
            assert!(matches!(rx.recv().await, Some(ServerMsg::Queued { bots: false })));
            let Some(ServerMsg::MatchStart { seed, you, opponent, .. }) = rx.recv().await else { panic!() };
            assert_eq!((you.name.as_str(), opponent.name.as_str(), opponent.is_bot), (me, them, false));
            seeds.push(seed);
        }
        assert_eq!(seeds[0], seeds[1], "both get the same pieces");
        // The game sends an effect before the skill that made it (one frame's messages).
        to_a.send(ClientMsg::Event(BoardEvent::Freeze { secs: 1.5 })).await.unwrap();
        to_a.send(ClientMsg::Event(BoardEvent::SkillFired { skill: "freeze".into(), power: 1.0 })).await.unwrap();
        assert!(matches!(rx_b.recv().await, Some(ServerMsg::Incoming(BoardEvent::SkillFired { .. }))));
        assert!(matches!(rx_b.recv().await, Some(ServerMsg::Incoming(BoardEvent::Freeze { .. }))), "the freeze waited for its skill");
        to_a.send(ClientMsg::Event(BoardEvent::Junk { rows: 500 })).await.unwrap(); // impossible: dropped
        for to in [&to_a, &to_b] {
            to.send(ClientMsg::PieceLocked(one_lock(30))).await.unwrap();
            to.send(ClientMsg::ToppedOut { score: 30 }).await.unwrap();
        }
        let (end_a, _, _) = until_end(&mut rx_a).await;
        let (end_b, _, _) = until_end(&mut rx_b).await;
        for end in [end_a, end_b] {
            assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Draw, reason: EndReason::Score, .. }), "same score: draw");
        }
        drop(to_b);
    }

    #[tokio::test(start_paused = true)]
    async fn the_countdown_drops_early_pieces() {
        let lobby = Lobby::new(Config { bots: false, start_in: 3.0, ..fast() });
        let (a, to_a, mut rx_a) = seat("ann");
        let (b, to_b, mut rx_b) = seat("bob");
        lobby.join(a);
        lobby.join(b);
        for rx in [&mut rx_a, &mut rx_b] {
            assert!(matches!(rx.recv().await, Some(ServerMsg::Queued { .. })));
            let Some(ServerMsg::MatchStart { start_in, .. }) = rx.recv().await else { panic!() };
            assert_eq!(start_in, 3.0);
        }
        // During the countdown: a big board and a top-out from ann, and an effect. All dropped.
        let state = BoardState { grid: vec![0; 162], score: 9_999, lines: 9, pending_junk: 0, over: false, redline: 0 };
        to_a.send(ClientMsg::PieceLocked(state)).await.unwrap();
        to_a.send(ClientMsg::Event(BoardEvent::Freeze { secs: 1.5 })).await.unwrap();
        to_a.send(ClientMsg::ToppedOut { score: 9_999 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(3100)).await;
        assert!(rx_b.try_recv().is_err(), "bob heard nothing of ann during the countdown");
        // After it, the scores that count: bob wins 30 to 10.
        to_a.send(ClientMsg::PieceLocked(one_lock(10))).await.unwrap();
        to_a.send(ClientMsg::ToppedOut { score: 10 }).await.unwrap();
        to_b.send(ClientMsg::PieceLocked(one_lock(30))).await.unwrap();
        to_b.send(ClientMsg::ToppedOut { score: 30 }).await.unwrap();
        let (end, _, _) = until_end(&mut rx_b).await;
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, your_score: 30, opponent_score: 10, .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn the_clock_starts_after_the_countdown() {
        let cfg = Config { start_in: 3.0, max_secs: 10.0, speed: 1.0, ..fast() };
        let (s, _to_room, mut rx) = seat("ann");
        start(cfg, Rooms::default(), s, Opponent::Bot(10));
        assert!(matches!(rx.recv().await, Some(ServerMsg::MatchStart { .. })));
        let t0 = tokio::time::Instant::now();
        let mut first_board = None;
        let end = loop {
            match rx.recv().await.expect("the room ends with match_end") {
                m @ ServerMsg::MatchEnd { .. } => break m,
                ServerMsg::OpponentBoard(_) if first_board.is_none() => first_board = Some(t0.elapsed()),
                _ => {}
            }
        };
        let took = t0.elapsed().as_secs_f64();
        assert!(first_board.unwrap() >= Duration::from_secs(3), "the bot waited for the countdown");
        assert!((12.95..13.5).contains(&took), "3 s countdown + 10 s match (16 ms ticks), took {took}");
        assert!(matches!(end, ServerMsg::MatchEnd { reason: EndReason::Timeout, .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_connection_loses() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (a, to_a, mut rx_a) = seat("ann");
        let (b, _to_b, mut rx_b) = seat("bob");
        lobby.join(a);
        lobby.join(b);
        drop(to_a); // ann's connection closed
        let (end, _, _) = until_end(&mut rx_b).await;
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, reason: EndReason::Disconnect, .. }));
        let _ = rx_a.recv().await;
    }

    /// match_start for a protocol 3 seat: its room id and resume token.
    async fn started(rx: &mut mpsc::Receiver<Out>) -> (String, String) {
        loop {
            match rx.recv().await.expect("match_start") {
                (seq, ServerMsg::MatchStart { room_id, resume, rules, .. }) => {
                    assert_eq!(seq, 1, "the room's first message");
                    assert_eq!(rules.reconnect_secs, Some(20.0));
                    return (room_id, resume.expect("a resume token"));
                }
                (0, ServerMsg::Queued { .. }) => {}
                m => panic!("before match_start: {m:?}"),
            }
        }
    }

    /// Reads until match_end, returning it with its seq.
    async fn raw_end(rx: &mut mpsc::Receiver<Out>) -> (u64, ServerMsg) {
        loop {
            match rx.recv().await.expect("match_end") {
                m @ (_, ServerMsg::MatchEnd { .. }) => return m,
                _ => {}
            }
        }
    }

    /// A skill and the effect it makes, as the game sends them (numbered from `seq`).
    fn freeze(seq: u64) -> [(u64, ClientMsg); 2] {
        [
            (seq, ClientMsg::Event(BoardEvent::SkillFired { skill: "freeze".into(), power: 1.0 })),
            (seq + 1, ClientMsg::Event(BoardEvent::Freeze { secs: 1.5 })),
        ]
    }

    fn rush(seq: u64) -> [(u64, ClientMsg); 2] {
        [
            (seq, ClientMsg::Event(BoardEvent::SkillFired { skill: "rush".into(), power: 1.0 })),
            (seq + 1, ClientMsg::Event(BoardEvent::Rush { secs: 3.0 })),
        ]
    }

    /// A dropped player comes back within the grace: nothing is lost, what they missed
    /// comes again in order, and the match ends by the rules.
    #[tokio::test(start_paused = true)]
    async fn a_player_comes_back() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (a, to_a, mut rx_a) = raw_seat("ann", 3);
        let (b, to_b, mut rx_b) = raw_seat("bob", 3);
        lobby.join(a);
        lobby.join(b);
        let (room_id, token) = started(&mut rx_a).await;
        started(&mut rx_b).await;
        // bob freezes ann; ann reads it (seq 2, 3).
        for m in freeze(1) {
            to_b.send(m).await.unwrap();
        }
        let mut got = 0;
        for _ in 0..2 {
            let (seq, m) = rx_a.recv().await.unwrap();
            assert!(seq > got && matches!(m, ServerMsg::Incoming(_)));
            got = seq;
        }
        to_a.send((1, ClientMsg::PieceLocked(one_lock(30)))).await.unwrap();
        // ann's connection drops; bob is told, and rushes her while she's away.
        drop(to_a);
        drop(rx_a);
        loop {
            match rx_b.recv().await.unwrap() {
                (_, ServerMsg::OpponentBoard(_)) => {}
                (seq, ServerMsg::OpponentAway { secs }) => {
                    assert!(seq > 0 && secs == 20.0);
                    break;
                }
                m => panic!("{m:?}"),
            }
        }
        for m in rush(3) {
            to_b.send(m).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        // A wrong token or room gets nothing.
        let (out, _) = mpsc::channel(16);
        assert!(!lobby.rejoin(&room_id, "nope".into(), 0, out.clone(), mpsc::channel(1).1).await);
        assert!(!lobby.rejoin("no-room", token.clone(), 0, out, mpsc::channel(1).1).await);
        // Ann comes back 10 s later.
        let (out, mut rx_a) = mpsc::channel(4096);
        let (to_a, inbox) = mpsc::channel(256);
        assert!(lobby.rejoin(&room_id, token, got, out, inbox).await);
        assert!(matches!(rx_a.recv().await, Some((0, ServerMsg::Resumed { got: 1 }))), "the room read her board");
        let mut missed = Vec::new();
        while let Ok((seq, m)) = rx_a.try_recv() {
            missed.push(seq);
            assert!(matches!(m, ServerMsg::Incoming(_)), "{m:?}");
        }
        assert_eq!(missed, [got + 1, got + 2], "the rush, in order");
        loop {
            match rx_b.recv().await.unwrap() {
                (_, ServerMsg::OpponentBack) => break,
                (_, ServerMsg::OpponentBoard(_)) => {}
                m => panic!("{m:?}"),
            }
        }
        // She sends her board again (already read: skipped), then both finish.
        to_a.send((1, ClientMsg::PieceLocked(one_lock(999)))).await.unwrap();
        to_a.send((2, ClientMsg::ToppedOut { score: 30 })).await.unwrap();
        to_b.send((5, ClientMsg::PieceLocked(one_lock(10)))).await.unwrap();
        to_b.send((6, ClientMsg::ToppedOut { score: 10 })).await.unwrap();
        let (seq, end) = raw_end(&mut rx_a).await;
        assert!(seq > got + 2);
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, reason: EndReason::Score, your_score: 30, .. }), "{end:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_player_who_doesnt_come_back_loses() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (a, to_a, mut rx_a) = raw_seat("ann", 3);
        let (b, _to_b, mut rx_b) = raw_seat("bob", 3);
        lobby.join(a);
        lobby.join(b);
        started(&mut rx_a).await;
        started(&mut rx_b).await;
        let t0 = Instant::now();
        drop(to_a);
        let (_, end) = raw_end(&mut rx_b).await;
        let waited = t0.elapsed().as_secs_f64();
        assert!((20.0..20.5).contains(&waited), "the grace is 20 s: {waited}");
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, reason: EndReason::Disconnect, .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn leaving_is_still_a_loss_at_once() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (a, to_a, mut rx_a) = raw_seat("ann", 3);
        let (b, _to_b, mut rx_b) = raw_seat("bob", 3);
        lobby.join(a);
        lobby.join(b);
        started(&mut rx_a).await;
        started(&mut rx_b).await;
        let t0 = Instant::now();
        to_a.send((0, ClientMsg::Leave)).await.unwrap();
        let (_, end) = raw_end(&mut rx_b).await;
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, reason: EndReason::Disconnect, .. }));
    }

    /// The match ended while she was away: coming back still gets her match_end.
    #[tokio::test(start_paused = true)]
    async fn coming_back_after_the_end_gets_match_end() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (a, to_a, mut rx_a) = raw_seat("ann", 3);
        let (b, to_b, mut rx_b) = raw_seat("bob", 3);
        lobby.join(a);
        lobby.join(b);
        let (room_id, token) = started(&mut rx_a).await;
        started(&mut rx_b).await;
        to_a.send((1, ClientMsg::PieceLocked(one_lock(30)))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(to_a);
        drop(rx_a);
        to_b.send((1, ClientMsg::PieceLocked(one_lock(10)))).await.unwrap();
        to_b.send((2, ClientMsg::ToppedOut { score: 10 })).await.unwrap();
        let (_, end) = raw_end(&mut rx_b).await;
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Loss, reason: EndReason::Score, .. }));
        tokio::time::sleep(Duration::from_secs(30)).await;
        let (out, mut rx_a) = mpsc::channel(4096);
        let (_to_a, inbox) = mpsc::channel(256);
        assert!(lobby.rejoin(&room_id, token.clone(), 1, out, inbox).await);
        assert!(matches!(rx_a.recv().await, Some((0, ServerMsg::Resumed { got: 1 }))));
        let (_, end) = raw_end(&mut rx_a).await;
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, your_score: 30, .. }));
        // A minute after the end, the room is gone.
        tokio::time::sleep(Duration::from_secs(31)).await;
        let (out, _) = mpsc::channel(16);
        assert!(!lobby.rejoin(&room_id, token, 0, out, mpsc::channel(1).1).await);
    }

    /// A protocol 4 or 5 game against the bot, as main.gd plays it: each lock as `placed`,
    /// then that frame's effects and board. The room's replay agrees with every report, by
    /// the rules of that game's version; made-up scores are noticed.
    #[tokio::test(start_paused = true)]
    async fn a_protocol_4_or_5_game_is_replayed() {
        for (cheat, protocol) in [(false, 4), (true, 4), (false, 5), (true, 5)] {
            let cfg = Config { max_secs: 120.0, ..fast() };
            let (s, to_room, mut rx) = raw_seat("ann", protocol);
            start(cfg.clone(), Rooms::default(), s, Opponent::Bot(50)); // a bot that sends junk
            let Some((_, ServerMsg::MatchStart { seed, room_id, .. })) = rx.recv().await else { panic!("match_start") };
            let mut board = Board::new(seed.parse().unwrap());
            board.passives = false;
            board.legacy = protocol < 5;
            board.record = true;
            let mut bot = Bot::for_stage(50, 7);
            let mut shown = (-1, false, -1, -1);
            let mut seq = 0;
            let mut send = |m: ClientMsg| {
                seq += 1;
                (seq, m)
            };
            let dt = TICK.as_secs_f64() * cfg.speed;
            let mut got_junk = 0;
            'play: loop {
                tokio::time::sleep(TICK).await;
                while let Ok((_, m)) = rx.try_recv() {
                    match m {
                        ServerMsg::Incoming(e) => {
                            if let Some(effect) = e.effect() {
                                got_junk += matches!(effect, Effect::Junk(_)) as i32;
                                board.apply(effect);
                            }
                        }
                        ServerMsg::MatchEnd { .. } => break 'play,
                        _ => {}
                    }
                }
                board.update(dt);
                bot.update(&mut board, dt);
                let mut out = Vec::new();
                for p in board.placed.drain(..) {
                    out.push(send(ClientMsg::Placed(p)));
                }
                for e in board.outbox.drain(..) {
                    out.push(send(ClientMsg::Event(BoardEvent::from_effect(e))));
                }
                board.fired.clear();
                let now = (board.piece_id, board.over, board.pending_garbage, board.score);
                if now != shown {
                    shown = now;
                    let score = board.score + if cheat && board.piece_id > 20 { 5000 } else { 0 };
                    out.push(send(ClientMsg::PieceLocked(BoardState {
                        grid: board.colors(),
                        score,
                        lines: board.lines,
                        pending_junk: board.pending_garbage,
                        over: board.over,
                        redline: 0,
                    })));
                    if board.over {
                        out.push(send(ClientMsg::ToppedOut { score }));
                    }
                }
                for m in out {
                    to_room.send(m).await.unwrap();
                }
            }
            assert!(got_junk > 0 && board.piece_id > 30, "a real match: {} pieces, {got_junk} junk", board.piece_id);
            let shadows = SHADOWS.lock().unwrap();
            let (_, shadow) = shadows.iter().find(|(id, _)| *id == room_id).expect("the room ended");
            if cheat {
                assert!(shadow[0].ends_with(" off") && shadow[1] == "-", "every made-up score counts: {shadow:?}");
            } else {
                assert_eq!(shadow, &["ok", "-"]);
            }
        }
    }

    /// Protocol 2 and 3 in one match: each gets its own kind of messages, and a protocol 2
    /// drop is still a loss at once.
    #[tokio::test(start_paused = true)]
    async fn protocol_2_and_3_play_together() {
        let lobby = Lobby::new(Config { bots: false, ..fast() });
        let (a, to_a, mut rx_a) = seat("old"); // protocol 2: the adapter checks there's no seq
        let (b, to_b, mut rx_b) = raw_seat("new", 3);
        lobby.join(a);
        lobby.join(b);
        assert!(matches!(rx_a.recv().await, Some(ServerMsg::Queued { .. })));
        let Some(ServerMsg::MatchStart { resume, rules, .. }) = rx_a.recv().await else { panic!() };
        assert!(resume.is_none() && rules.reconnect_secs.is_none(), "protocol 2: no resume");
        started(&mut rx_b).await;
        for m in freeze(1) {
            to_b.send(m).await.unwrap();
        }
        assert!(matches!(rx_a.recv().await, Some(ServerMsg::Incoming(BoardEvent::SkillFired { .. }))));
        assert!(matches!(rx_a.recv().await, Some(ServerMsg::Incoming(BoardEvent::Freeze { .. }))));
        to_a.send(ClientMsg::PieceLocked(one_lock(30))).await.unwrap();
        assert!(matches!(rx_b.recv().await, Some((seq, ServerMsg::OpponentBoard(_))) if seq > 1));
        let t0 = Instant::now();
        drop(to_a);
        let (_, end) = raw_end(&mut rx_b).await;
        assert!(t0.elapsed() < Duration::from_secs(1), "no grace for protocol 2");
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, reason: EndReason::Disconnect, .. }));
    }

    fn restarting(m: Option<ServerMsg>) -> bool {
        matches!(m, Some(ServerMsg::Error { code, .. }) if code == "server_restarting")
    }

    /// A restart (drain) refuses new matches but waits for the running one to finish.
    #[tokio::test(start_paused = true)]
    async fn a_restart_lets_running_matches_finish() {
        let lobby = Lobby::new(fast());
        let (s, to_room, mut rx) = seat("ann");
        lobby.join(s);
        assert!(matches!(rx.recv().await, Some(ServerMsg::Queued { .. })));
        assert!(matches!(rx.recv().await, Some(ServerMsg::MatchStart { .. })));
        let drain = tokio::spawn({
            let lobby = lobby.clone();
            async move { lobby.drain().await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (late, _late_in, mut late_rx) = seat("bob");
        lobby.join(late);
        assert!(matches!(late_rx.recv().await, Some(ServerMsg::Queued { .. })));
        assert!(restarting(late_rx.recv().await), "no new match while draining");
        assert!(!drain.is_finished(), "still waiting for ann's match");
        to_room.send(ClientMsg::ToppedOut { score: 0 }).await.unwrap();
        let (end, _, _) = until_end(&mut rx).await;
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Loss, .. }));
        let t0 = Instant::now();
        let s = drain.await.unwrap();
        assert!(t0.elapsed() < Duration::from_secs(1), "done once the match ended");
        assert_eq!((s.started, s.ended, s.queued, s.bot_rooms), (1, [1, 0, 0, 0], 0, 0));
    }

    /// A match still playing when the drain runs out ends with server_restarting and no
    /// result: nothing is saved.
    #[tokio::test(start_paused = true)]
    async fn a_restart_stops_matches_that_play_on() {
        let saved = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lobby = Lobby::new(Config { drain_secs: 5.0, speed: 1.0, ..fast() });
        let (mut s, _to_room, mut rx) = raw_seat("ann", 3);
        let record = saved.clone();
        s.record = Some(Box::new(move |r| {
            record.lock().unwrap().push(r);
            Box::pin(async { None })
        }));
        lobby.join(s);
        while !matches!(rx.recv().await, Some((_, ServerMsg::MatchStart { .. }))) {}
        let t0 = Instant::now();
        let s = lobby.drain().await;
        let took = t0.elapsed();
        assert!(took >= Duration::from_secs(5) && took < Duration::from_secs(11), "{took:?}");
        let mut last = None;
        while let Ok((_, m)) = rx.try_recv() {
            assert!(!matches!(m, ServerMsg::MatchEnd { .. }), "no result");
            last = Some(m);
        }
        assert!(restarting(last), "the game hears why");
        assert!(saved.lock().unwrap().is_empty(), "nothing saved");
        assert_eq!((s.ended, s.bot_rooms), ([0, 0, 0, 1], 0));
        assert!(lobby.rooms.get("anything").is_none() && lobby.rooms.map.lock().unwrap().is_empty());
    }

    /// A room of two players has no ticker: it still ends on time, drops an effect nothing
    /// paid for after HOLD, and both results are saved at once.
    #[tokio::test(start_paused = true)]
    async fn a_pvp_room_wakes_when_something_is_due() {
        let saving = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = || -> Recorder {
            let saving = saving.clone();
            Box::new(move |_| {
                saving.lock().unwrap().push(Instant::now());
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(1)).await; // a slow database
                    None
                })
            })
        };
        let cfg = Config { bots: false, max_secs: 80.0, start_in: 2.0, ..fast() }; // 10 s of real time
        let rooms = Rooms::default();
        let (mut a, to_a, mut rx_a) = seat("ann");
        let (mut b, _to_b, mut rx_b) = seat("bob");
        a.record = Some(recorder());
        b.record = Some(recorder());
        let t0 = Instant::now();
        start(cfg, rooms.clone(), a, Opponent::Player(b));
        tokio::time::sleep(Duration::from_secs(3)).await;
        to_a.send(ClientMsg::Event(BoardEvent::Freeze { secs: 1.5 })).await.unwrap(); // no skill fired
        let mut freezes = 0;
        let end = loop {
            match rx_b.recv().await.unwrap() {
                ServerMsg::Incoming(BoardEvent::Freeze { .. }) => freezes += 1,
                m @ ServerMsg::MatchEnd { .. } => break m,
                _ => {}
            }
        };
        assert_eq!(freezes, 0);
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Draw, reason: EndReason::Timeout, .. }));
        let took = t0.elapsed();
        assert!(took >= Duration::from_secs(13) && took < Duration::from_millis(13_100), "2 s countdown + 10 s + 1 s saving: {took:?}");
        let saves = saving.lock().unwrap().clone();
        assert_eq!(saves.len(), 2);
        assert_eq!(saves[0], saves[1], "both saved at once");
        assert!(matches!(rx_a.recv().await, Some(ServerMsg::MatchStart { .. })));
        let s = rooms.stats.take(0);
        assert_eq!((s.ended, s.refused), ([0, 1, 0, 0], 1), "the freeze was refused after waiting");
    }

    /// After a resume the game sends again what the room hadn't read, but only its latest
    /// board. The room counts the boards it never got (the gap in seqs) as locks, so the
    /// referee doesn't hold back a real game's numbers or skills.
    #[tokio::test(start_paused = true)]
    async fn boards_skipped_by_a_resume_dont_hold_the_score_back() {
        let cfg = Config { max_secs: 120.0, ..fast() };
        let rooms = Rooms::default();
        let (s, to_room, mut rx) = raw_seat("ann", 3);
        start(cfg.clone(), rooms.clone(), s, Opponent::Bot(10));
        let seed = loop {
            if let Some((_, ServerMsg::MatchStart { seed, .. })) = rx.recv().await {
                break seed;
            }
        };
        let deck = Deck::bot();
        let mut board = Board::new(seed.parse().unwrap());
        board.set_loadout(deck.skills, deck.passives);
        board.passives = false;
        board.legacy = true; // a protocol 3 game
        let mut bot = Bot::for_stage(50, 7);
        let mut shown = (-1, false, -1, -1);
        let dt = TICK.as_secs_f64() * cfg.speed;
        let (mut seq, mut frame, mut skipped) = (0u64, 0u64, 0);
        let mut backlog: Vec<(u64, ClientMsg)> = Vec::new();
        let mut latest: Option<(u64, ClientMsg)> = None;
        let end = 'play: loop {
            tokio::time::sleep(TICK).await;
            frame += 1;
            while let Ok((_, m)) = rx.try_recv() {
                match m {
                    ServerMsg::Incoming(e) => {
                        if let Some(effect) = e.effect() {
                            board.apply(effect);
                        }
                    }
                    m @ ServerMsg::MatchEnd { .. } => break 'play m,
                    _ => {}
                }
            }
            board.update(dt);
            bot.update(&mut board, dt);
            let away = frame % 300 >= 240; // 1 s of every 5 the connection is down
            let mut msgs: Vec<ClientMsg> = board.outbox.drain(..).map(|e| ClientMsg::Event(BoardEvent::from_effect(e))).collect();
            msgs.extend(board.fired.drain(..).map(|(s, power)| ClientMsg::Event(BoardEvent::SkillFired { skill: s.name().into(), power })));
            let now = (board.piece_id, board.over, board.pending_garbage, board.score);
            let mut state = None;
            if now != shown {
                shown = now;
                state = Some(ClientMsg::PieceLocked(BoardState {
                    grid: board.colors(),
                    score: board.score,
                    lines: board.lines,
                    pending_junk: board.pending_garbage,
                    over: board.over,
                    redline: 0,
                }));
            }
            for m in msgs {
                seq += 1;
                backlog.push((seq, m));
            }
            if let Some(m) = state {
                seq += 1;
                if latest.replace((seq, m)).is_some() {
                    skipped += 1; // an older board, never sent
                }
            }
            if board.over {
                seq += 1;
                backlog.push((seq, ClientMsg::ToppedOut { score: board.score }));
            }
            if !away {
                // Connected (or back): everything waiting, in seq order.
                backlog.extend(latest.take());
                backlog.sort_by_key(|(n, _)| *n);
                for m in backlog.drain(..) {
                    to_room.send(m).await.unwrap();
                }
            }
        };
        assert!(skipped > 5, "boards skipped: {skipped}");
        let ServerMsg::MatchEnd { your_score, .. } = end else { unreachable!() };
        assert!(your_score > 0);
        assert_eq!(rooms.stats.take(0).refused, 0, "nothing held back");
    }
}
