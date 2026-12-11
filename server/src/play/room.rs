//! A match room: one task per match. It passes each player's board and effects to the
//! other, plays the bot's board when one side is a bot, and decides the result with
//! the online win rule (`sim::outcome`). Play begins `start_in` seconds after match_start;
//! until then only leaving counts. Each player's board runs on their phone; a referee
//! (referee.rs) holds what they report to what a real game could send.

use std::time::Duration;

use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    protocol::{BoardEvent, BoardState, ClientMsg, EndReason, PlayerInfo, Rules, ServerMsg},
    referee::{Referee, Verdict},
    Config, Recorder, Seat,
};
use crate::sim::{
    board::{Board, Passive},
    bot::Bot,
    outcome, Deck, Outcome,
};

const TICK: Duration = Duration::from_millis(16);
/// How long match_end waits for a result to be saved.
const RECORD_WAIT: Duration = Duration::from_secs(5);
/// How long an effect waits for what pays for it (the rest of its frame's messages).
const HOLD: Duration = Duration::from_secs(2);
/// Effects one player may have waiting at once.
const MOST_HELD: usize = 64;

/// The server's player: a board and the bot that plays it.
struct Robot {
    board: Board,
    bot: Bot,
    /// What the human last saw of the board, to send it again only when it changed.
    shown: (i32, bool, i32, i64),
}

enum Driver {
    Human(mpsc::Sender<ServerMsg>),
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
    held: Vec<(tokio::time::Instant, BoardEvent)>,
}

impl Side {
    fn send(&self, m: ServerMsg) {
        if let Driver::Human(out) = &self.driver {
            let _ = out.try_send(m); // a gone player is noticed through their inbox closing
        }
    }
}

/// Starts a match between `a` and `b`, or a bot when `b` is None.
pub fn start(cfg: Config, a: Seat, b: Option<Seat>) {
    tokio::spawn(run(cfg, a, b));
}

async fn run(cfg: Config, a: Seat, b: Option<Seat>) {
    let room_id = Uuid::new_v4().to_string();
    let seed = rand::random::<u64>() >> 1; // under 2^63, so the game's signed ints hold it as is
    let (tx, mut rx) = mpsc::channel::<(usize, Option<ClientMsg>)>(256);

    let mut sides = Vec::new();
    for (i, seat) in [Some(a), b].into_iter().enumerate() {
        match seat {
            Some(seat) => {
                let tx = tx.clone();
                let mut inbox = seat.inbox;
                tokio::spawn(async move {
                    while let Some(m) = inbox.recv().await {
                        if tx.send((i, Some(m))).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send((i, None)).await; // the connection closed
                });
                sides.push(Side {
                    info: PlayerInfo { name: seat.name, is_bot: false, deck: seat.deck_data },
                    driver: Driver::Human(seat.out),
                    record: seat.record,
                    score: 0,
                    over: false,
                    redline: 0,
                    referee: Some(Referee::new(&seat.deck, cfg.gem_passives)),
                    held: Vec::new(),
                });
            }
            None => {
                let deck = Deck::bot();
                let mut board = Board::new(seed);
                board.set_loadout(deck.skills, deck.passives);
                board.passives = cfg.gem_passives;
                sides.push(Side {
                    info: PlayerInfo {
                        name: format!("Stage {} Bot", cfg.bot_stage),
                        is_bot: true,
                        deck: super::protocol::DeckData { version: 1, skins: deck.looks },
                    },
                    driver: Driver::Bot(Box::new(Robot {
                        board,
                        bot: Bot::for_stage(cfg.bot_stage, rand::random()),
                        shown: (-1, false, -1, -1),
                    })),
                    record: None,
                    score: 0,
                    over: false,
                    redline: 0,
                    referee: None,
                    held: Vec::new(),
                });
            }
        }
    }
    drop(tx);
    tracing::info!(room = %room_id, bot = sides[1].info.is_bot, "match started");

    let rules = Rules { gem_passives: cfg.gem_passives, max_secs: cfg.max_secs, speed: cfg.speed };
    for i in 0..2 {
        sides[i].send(ServerMsg::MatchStart {
            room_id: room_id.clone(),
            seed: seed.to_string(),
            start_in: cfg.start_in,
            you: sides[i].info.clone(),
            opponent: sides[1 - i].info.clone(),
            rules: rules.clone(),
        });
    }

    // The countdown (VS screens): no game time, no bot, and players' boards are not sent on.
    let play_at = tokio::time::Instant::now() + Duration::from_secs_f64(cfg.start_in);
    let dt = TICK.as_secs_f64() * cfg.speed;
    let mut game_time = 0.0;
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (result, reason) = loop {
        tokio::select! {
            _ = ticker.tick() => {
                if tokio::time::Instant::now() < play_at {
                    continue;
                }
                game_time += dt;
                for i in 0..2 {
                    step_bot(&mut sides, i, dt);
                    expire(&room_id, &mut sides[i], i);
                }
            }
            msg = rx.recv() => {
                let (i, msg) = match msg {
                    Some(m) => m,
                    None => break (Outcome::Draw, EndReason::Disconnect), // nobody left to tell
                };
                match msg {
                    None | Some(ClientMsg::Leave) => {
                        // the player who left loses; result is from side 0's view
                        break (if i == 0 { Outcome::Loss } else { Outcome::Win }, EndReason::Disconnect);
                    }
                    Some(_) if tokio::time::Instant::now() < play_at => {} // too early: dropped
                    Some(m) => from_player(&room_id, &mut sides, i, m, game_time),
                }
            }
        }
        let time_up = game_time >= cfg.max_secs;
        if let Some(r) = outcome(sides[0].over, sides[0].score, sides[1].over, sides[1].score, time_up) {
            break (r, if time_up && !(sides[0].over && sides[1].over) { EndReason::Timeout } else { EndReason::Score });
        }
    };

    // Each player's result is saved first (a player who left too: leaving is a loss), so
    // match_end can carry their trophies. A slow database only leaves them out.
    for (i, r) in [(0, result), (1, result.flip())] {
        let trophies = match sides[i].record.take() {
            Some(save) => tokio::time::timeout(RECORD_WAIT, save(r)).await.ok().flatten(),
            None => None,
        };
        sides[i].send(ServerMsg::MatchEnd {
            result: r,
            reason,
            your_score: sides[i].score,
            opponent_score: sides[1 - i].score,
            trophies,
        });
    }
    let refused: Vec<u32> = sides.iter().map(|s| s.referee.as_ref().map_or(0, |r| r.refused.values().sum())).collect();
    tracing::info!(room = %room_id, ?result, ?reason, secs = game_time.round(), ?refused, "match ended");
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
            to.send(ServerMsg::Incoming(e));
        }
        Driver::Bot(robot) => {
            if let Some(effect) = e.effect() {
                robot.board.apply(effect);
            }
        }
    }
}

/// A message from player `i` at game time `t`, after its referee's say.
fn from_player(room: &str, sides: &mut [Side], i: usize, m: ClientMsg, t: f64) {
    if sides[i].over {
        return; // a board that already topped out keeps its final score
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
        ClientMsg::JoinQueue { .. } | ClientMsg::Leave => {}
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

    fn seat(name: &str) -> (Seat, mpsc::Sender<ClientMsg>, mpsc::Receiver<ServerMsg>) {
        let (out_tx, out_rx) = mpsc::channel(4096);
        let (in_tx, in_rx) = mpsc::channel(256);
        let deck = Deck::bot(); // every skill once
        let seat = Seat {
            name: name.into(),
            deck_data: DeckData { version: 1, skins: deck.looks.clone() },
            deck,
            out: out_tx,
            inbox: in_rx,
            record: None,
        };
        (seat, in_tx, out_rx)
    }

    fn fast() -> Config {
        Config { speed: 8.0, bot_delay: Duration::from_millis(10), start_in: 0.0, ..Config::default() }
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

    /// A board with one block more than an empty one, and this score.
    fn one_lock(score: i64) -> BoardState {
        let mut grid = vec![0u8; 162];
        grid[161] = 10;
        BoardState { grid, score, lines: 0, pending_junk: 0, over: false, redline: 0 }
    }

    #[tokio::test(start_paused = true)]
    async fn an_impossible_score_doesnt_count() {
        let (s, to_room, mut rx) = seat("ann");
        start(Config { max_secs: 60.0, ..fast() }, s, None);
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
        start(cfg.clone(), s, None);
        let Some(ServerMsg::MatchStart { seed, .. }) = rx.recv().await else { panic!("match_start") };
        let mut board = Board::new(seed.parse().unwrap());
        board.passives = false;
        let mut bot = Bot::for_stage(50, 7);
        let mut shown = (-1, false, -1, -1);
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
                to_room.send(ClientMsg::PieceLocked(state)).await.unwrap();
                if board.over {
                    to_room.send(ClientMsg::ToppedOut { score: board.score }).await.unwrap();
                }
            }
        };
        let ServerMsg::MatchEnd { your_score, .. } = end else { unreachable!() };
        assert!(board.score > 0);
        assert_eq!(your_score, board.score, "the board's score counted");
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
        start(fast(), s, None);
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
        let (mut a, to_a, rx_a) = seat("ann");
        let (mut b, _to_b, mut rx_b) = seat("bob");
        a.record = Some(recorder("ann"));
        b.record = Some(recorder("bob"));
        lobby.join(a);
        lobby.join(b);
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
        start(cfg, s, None);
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
}
