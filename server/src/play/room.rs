//! A match room: one task per match. It passes each player's board and effects to the
//! other, plays the bot's board when one side is a bot, and decides the result with
//! the online win rule (`sim::outcome`). Play begins `start_in` seconds after match_start;
//! until then only leaving counts. Phase 1 trusts what players report about their
//! own boards; the server only refuses messages no game could send.

use std::time::Duration;

use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    protocol::{BoardEvent, BoardState, ClientMsg, EndReason, PlayerInfo, Rules, ServerMsg},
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
                    Some(m) => from_player(&mut sides, i, m),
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
    tracing::info!(room = %room_id, ?result, ?reason, secs = game_time.round(), "match ended");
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

/// An effect for side `to`: a player gets it to apply, the bot's board takes it at once.
fn deliver(to: &mut Side, e: BoardEvent) {
    match &mut to.driver {
        Driver::Human(_) => to.send(ServerMsg::Incoming(e)),
        Driver::Bot(robot) => {
            if let Some(effect) = e.effect() {
                robot.board.apply(effect);
            }
        }
    }
}

/// A message from player `i`.
fn from_player(sides: &mut [Side], i: usize, m: ClientMsg) {
    match m {
        ClientMsg::PieceLocked(state) => {
            if state.check().is_err() || sides[i].over {
                return; // a board that already topped out keeps its final score
            }
            sides[i].score = state.score;
            sides[i].redline = state.redline;
            sides[i].over = state.over;
            sides[1 - i].send(ServerMsg::OpponentBoard(state));
        }
        ClientMsg::Event(e) => {
            if e.check().is_ok() && !sides[i].over {
                deliver(&mut sides[1 - i], e);
            }
        }
        ClientMsg::ToppedOut { score } => {
            if !sides[i].over {
                sides[i].score = score.max(0);
                sides[i].over = true;
            }
        }
        ClientMsg::JoinQueue { .. } | ClientMsg::Leave => {}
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
        let looks: Vec<String> = vec!["default".into(); 9];
        assert!(Deck::check(&looks).is_ok());
        let seat = Seat {
            name: name.into(),
            deck_data: DeckData { version: 1, skins: looks },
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

    #[tokio::test(start_paused = true)]
    async fn a_high_score_wins_against_the_bot() {
        let (s, to_room, mut rx) = seat("ann");
        start(Config { max_secs: 60.0, ..fast() }, s, None);
        let mut grid = vec![0u8; 162];
        grid[161] = 10;
        let state = BoardState { grid, score: 1_000_000, lines: 99, pending_junk: 0, over: false, redline: 0 };
        to_room.send(ClientMsg::PieceLocked(state)).await.unwrap();
        let (end, _, skills) = until_end(&mut rx).await;
        assert!(skills > 0, "the bot's skills were shown");
        match end {
            ServerMsg::MatchEnd { result, reason, your_score, .. } => {
                assert_eq!((result, your_score), (Outcome::Win, 1_000_000));
                assert!(matches!(reason, EndReason::Score | EndReason::Timeout));
            }
            _ => unreachable!(),
        }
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
        to_a.send(ClientMsg::Event(BoardEvent::Freeze { secs: 1.5 })).await.unwrap();
        assert!(matches!(rx_b.recv().await, Some(ServerMsg::Incoming(BoardEvent::Freeze { .. }))));
        to_a.send(ClientMsg::Event(BoardEvent::Junk { rows: 500 })).await.unwrap(); // impossible: dropped
        to_a.send(ClientMsg::ToppedOut { score: 300 }).await.unwrap();
        to_b.send(ClientMsg::ToppedOut { score: 300 }).await.unwrap();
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
        // After it, the scores that count: bob wins 300 to 100.
        to_a.send(ClientMsg::ToppedOut { score: 100 }).await.unwrap();
        to_b.send(ClientMsg::ToppedOut { score: 300 }).await.unwrap();
        let (end, _, _) = until_end(&mut rx_b).await;
        assert!(matches!(end, ServerMsg::MatchEnd { result: Outcome::Win, your_score: 300, opponent_score: 100, .. }));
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
