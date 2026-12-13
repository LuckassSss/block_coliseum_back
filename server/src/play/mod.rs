//! Online 1 vs 1: the WebSocket at GET /v1/match/ws, the queue, and match rooms.
//!
//! A player connects with their session (`Authorization: Bearer <token>`, like the HTTP
//! API) and sends join_queue with their deck. One match per connection. See protocol.rs for
//! messages.
//!
//! The queue pairs players by trophies (read from their profile when they join): every
//! MATCH_EVERY it pairs the closest ones whose trophies differ by at most PAIR_WINDOW, plus
//! PAIR_WIDEN for every second the longer-waiting of the two has waited. With
//! ENABLE_BOT_MATCHMAKING on, a player nobody paired with in BOT_FILL_SECS plays a server
//! bot instead; its campaign stage follows their trophies (content.json trophies.bots).
//! Seats whose connection is gone are dropped from the queue.
//!
//! One connection per account: a newer one takes over and the older one is closed (a loss
//! if it was in a match). The server pings every PING_EVERY; a connection it hears nothing
//! from for SILENT_LIMIT is closed. A phone that loses its network often leaves the
//! connection half-open: nothing arrives and nothing fails, and without the ping the
//! player would be locked out and the opponent would watch a frozen board.
//!
//! A connection may send MESSAGES_PER_SEC messages a second (times MATCH_SPEED), with
//! bursts up to MESSAGE_BURST; the game sends a few per piece. Messages over that are
//! dropped, and a connection that keeps it up is closed with error `flood`.
//!
//! Settings, from the environment:
//!   ENABLE_BOT_MATCHMAKING  true   a bot when no player is found (false: wait for a player)
//!   BOT_FILL_SECS           8      seconds in the queue before a bot takes the other seat
//!                                  (0: a bot at once, unless a player is waiting)
//!   ONLINE_GEM_PASSIVES     false  gem skins' passives in online matches
//!   MATCH_START_IN          3      seconds between match_start and play (the VS screen)
//!   MATCH_MAX_SECS          600    game seconds before the higher score wins
//!   MATCH_SPEED             1      debug only: boards run this many times faster
//!   RECONNECT_SECS          20     real seconds a dropped player (protocol 3) has to come back;
//!                                  0: a drop is a loss at once
//!   DRAIN_SECS              60     on shutdown, how long running matches may play on (keep
//!                                  docker-compose's stop_grace_period above it)
//!
//! Shutdown (SIGTERM, a deploy) drains first: join_queue gets error `server_restarting`,
//! running matches play on for up to DRAIN_SECS, then those still playing end with that
//! error and no result. A resume still works while draining.
//!
//! Every minute the server logs a `stats` line (stats.rs), unless nothing happened.

pub mod protocol;
pub mod referee;
pub mod room;
pub mod shadow;
pub mod stats;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use sqlx::PgPool;
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};
use uuid::Uuid;

use crate::sim::{content, Deck};
use protocol::{ClientMsg, DeckData, ServerMsg, TrophyChange, OLDEST_PROTOCOL, PROTOCOL_VERSION};

/// A message to a player's connection, with its seq (0: none).
pub type Out = (u64, ServerMsg);
/// A player's messages to the room, with their seq (0: none).
pub type Inbox = mpsc::Receiver<(u64, ClientMsg)>;

/// Saves a player's match result (trophies, online_played) once the room decided it, even
/// when they already left; answers their trophies, or None when it couldn't be saved.
pub type Recorder = Box<
    dyn FnOnce(crate::sim::Outcome) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<TrophyChange>> + Send>>
        + Send,
>;

/// How often the queue looks for pairs (and for players a bot should take).
const MATCH_EVERY: Duration = Duration::from_millis(500);
/// Two players pair when their trophies differ by at most PAIR_WINDOW, plus PAIR_WIDEN for
/// every second the longer-waiting of the two has waited.
const PAIR_WINDOW: f64 = 200.0;
const PAIR_WIDEN: f64 = 25.0;
/// Messages a slow connection may have waiting before it counts as gone.
const QUEUE: usize = 256;
/// How often the server pings each connection (the game answers by itself).
const PING_EVERY: Duration = Duration::from_secs(5);
/// Nothing heard for this long (no message, no pong): the connection is gone.
const SILENT_LIMIT: Duration = Duration::from_secs(15);
/// A write that takes longer than this means the phone stopped reading.
const WRITE_LIMIT: Duration = Duration::from_secs(5);
/// Messages a player may send a second, and in one burst (times the match speed).
const MESSAGES_PER_SEC: f64 = 20.0;
const MESSAGE_BURST: f64 = 40.0;
/// Protocol 3: `alive` after this long with nothing else sent.
const ALIVE_EVERY: Duration = Duration::from_secs(2);
/// After the drain, how long connections get to send their last messages.
const FLUSH_LIMIT: Duration = Duration::from_secs(5);
/// What the game shows when the server is about to restart.
const RESTARTING: &str = "The server is updating. Try again in a minute";

/// A token bucket for one connection's messages.
struct Bucket {
    tokens: f64,
    rate: f64,
    burst: f64,
    last: Instant,
    dropped: u64,
}

#[derive(Debug, PartialEq)]
enum Take {
    Ok,
    Drop,
    /// Another full burst over the limit: the connection is closed.
    Flood,
}

impl Bucket {
    fn new(speed: f64) -> Bucket {
        let burst = MESSAGE_BURST * speed.max(1.0);
        Bucket { tokens: burst, rate: MESSAGES_PER_SEC * speed.max(1.0), burst, last: Instant::now(), dropped: 0 }
    }

    /// Takes one message. Dropped messages count too, so sending on and on over the
    /// limit ends in Flood.
    fn take(&mut self) -> Take {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * self.rate).min(self.burst);
        self.last = now;
        self.tokens -= 1.0;
        if self.tokens >= 0.0 {
            Take::Ok
        } else if self.tokens > -self.burst {
            self.dropped += 1;
            Take::Drop
        } else {
            Take::Flood
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// A bot when no player is found.
    pub bots: bool,
    /// Time in the queue before the bot comes.
    pub bot_fill: Duration,
    pub gem_passives: bool,
    /// Real seconds from match_start until play begins: both games show the VS screen.
    pub start_in: f64,
    pub max_secs: f64,
    pub speed: f64,
    pub reconnect_secs: f64,
    /// On shutdown: how long running matches may play on.
    pub drain_secs: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            bots: true,
            bot_fill: Duration::from_secs(8),
            gem_passives: false,
            start_in: 3.0,
            max_secs: 600.0,
            speed: 1.0,
            reconnect_secs: 20.0,
            drain_secs: 60.0,
        }
    }
}

impl Config {
    pub fn from_env() -> Config {
        fn var<T: std::str::FromStr>(name: &str) -> Option<T> {
            let v = std::env::var(name).ok()?;
            let parsed = v.trim().parse().ok();
            if parsed.is_none() {
                tracing::warn!("{name}={v} isn't valid; using the default");
            }
            parsed
        }
        let d = Config::default();
        Config {
            bots: var("ENABLE_BOT_MATCHMAKING").unwrap_or(d.bots),
            bot_fill: var::<f64>("BOT_FILL_SECS")
                .filter(|s| s.is_finite())
                .map(|s| Duration::from_secs_f64(s.clamp(0.0, 120.0)))
                .unwrap_or(d.bot_fill),
            gem_passives: var("ONLINE_GEM_PASSIVES").unwrap_or(d.gem_passives),
            start_in: var::<f64>("MATCH_START_IN").unwrap_or(d.start_in).clamp(0.0, 10.0),
            max_secs: var::<f64>("MATCH_MAX_SECS").unwrap_or(d.max_secs).clamp(10.0, 3600.0),
            speed: var::<f64>("MATCH_SPEED").unwrap_or(d.speed).clamp(0.25, 16.0),
            reconnect_secs: var::<f64>("RECONNECT_SECS").unwrap_or(d.reconnect_secs).clamp(0.0, 120.0),
            drain_secs: var::<f64>("DRAIN_SECS").unwrap_or(d.drain_secs).clamp(0.0, 600.0),
        }
    }
}

/// A player waiting for, or playing, a match: their connection's two channels.
pub struct Seat {
    pub name: String,
    /// Checked with `Deck::check` before the player joins the queue.
    pub deck_data: DeckData,
    /// What `Deck::check` made of it: the referee reads the skills and passives.
    pub deck: Deck,
    /// The game's protocol version (2 to 4): 3 and up can reconnect, 4 reports its locks.
    pub protocol: u32,
    /// Their trophies when they joined: the queue pairs by these, and the bot's stage.
    pub trophies: i64,
    pub out: mpsc::Sender<Out>,
    pub inbox: Inbox,
    /// None in tests: nothing is saved.
    pub record: Option<Recorder>,
}

impl Seat {
    /// Queues a message; false when the connection is gone or too far behind.
    pub fn send(&self, m: ServerMsg) -> bool {
        self.out.try_send((0, m)).is_ok()
    }
}

/// Players waiting for a match, and whether the matchmaker task is running.
#[derive(Default)]
struct Queue {
    /// Since when each one waits, in the order they joined.
    seats: Vec<(Instant, Seat)>,
    matching: bool,
}

pub struct Lobby {
    pub cfg: Config,
    queue: Mutex<Queue>,
    /// Each connected account's newest connection: its number and how to tell it to end.
    connected: Mutex<HashMap<Uuid, (u64, oneshot::Sender<()>)>>,
    next_connection: AtomicU64,
    rooms: room::Rooms,
    /// Shutting down: no new matches.
    draining: AtomicBool,
}

impl Lobby {
    pub fn new(cfg: Config) -> Arc<Lobby> {
        Arc::new(Lobby {
            cfg,
            queue: Mutex::new(Queue::default()),
            connected: Mutex::new(HashMap::new()),
            next_connection: AtomicU64::new(0),
            rooms: room::Rooms::default(),
            draining: AtomicBool::new(false),
        })
    }

    fn stats(&self) -> &stats::Stats {
        &self.rooms.stats
    }

    fn draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }

    /// Marks the account connected. Its older connection, if any (another device, or one
    /// whose network died unnoticed), is told to end: the newest connection wins. The
    /// receiver fires when a newer one takes over.
    fn connect(self: &Arc<Self>, player: Uuid) -> (Connected, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let n = self.next_connection.fetch_add(1, Ordering::Relaxed);
        self.stats().connections.fetch_add(1, Ordering::Relaxed);
        if let Some((_, older)) = self.connected.lock().unwrap().insert(player, (n, tx)) {
            let _ = older.send(());
        }
        (Connected(self.clone(), player, n), rx)
    }

    /// Puts a player in the queue; the matchmaker finds them an opponent.
    pub fn join(self: &Arc<Self>, seat: Seat) {
        seat.send(ServerMsg::Queued { bots: self.cfg.bots });
        let mut q = self.queue.lock().unwrap();
        q.seats.push((Instant::now(), seat));
        if !q.matching {
            q.matching = true;
            tokio::spawn(self.clone().matchmaker());
        }
    }

    /// Runs while anyone waits: every MATCH_EVERY, one pass of `match_up`.
    async fn matchmaker(self: Arc<Self>) {
        let mut every = tokio::time::interval(MATCH_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let mut q = self.queue.lock().unwrap();
            self.match_up(&mut q.seats);
            if q.seats.is_empty() {
                q.matching = false;
                return;
            }
        }
    }

    /// Drops seats whose connection is gone, starts matches for the pairs, and gives a bot
    /// to whoever waited `bot_fill` without one. While draining, everyone waiting is told
    /// the server is restarting.
    fn match_up(&self, seats: &mut Vec<(Instant, Seat)>) {
        seats.retain(|(_, seat)| !seat.out.is_closed());
        if self.draining() {
            for (_, seat) in seats.drain(..) {
                seat.send(error("server_restarting", RESTARTING));
            }
            return;
        }
        let now = Instant::now();
        let waiting: Vec<(i64, f64)> = seats.iter().map(|(since, seat)| (seat.trophies, (now - *since).as_secs_f64())).collect();
        let pairs = pairs(&waiting);
        let mut left: Vec<Option<(Instant, Seat)>> = seats.drain(..).map(Some).collect();
        for (i, j) in pairs {
            let (Some((a_since, a)), Some((b_since, b))) = (left[i].take(), left[j].take()) else { continue };
            self.stats().waited(now - a_since);
            self.stats().waited(now - b_since);
            room::start(self.cfg.clone(), self.rooms.clone(), a, room::Opponent::Player(b));
        }
        for (since, seat) in left.into_iter().flatten() {
            if self.cfg.bots && now - since >= self.cfg.bot_fill {
                self.stats().waited(now - since);
                let stage = content().trophies.bot_stage(seat.trophies);
                room::start(self.cfg.clone(), self.rooms.clone(), seat, room::Opponent::Bot(stage));
            } else {
                seats.push((since, seat));
            }
        }
    }

    /// Players in the queue whose connection is still open.
    fn queued(&self) -> i64 {
        self.queue.lock().unwrap().seats.iter().filter(|(_, seat)| !seat.out.is_closed()).count() as i64
    }

    /// Shutting down: refuses new matches, lets running ones play on for up to
    /// `drain_secs`, then stops the rest. Returns once their players had a moment to get
    /// the last messages, with the counts it logged last. Resumes still work meanwhile.
    pub async fn drain(&self) -> stats::Snapshot {
        self.draining.store(true, Ordering::Relaxed);
        for (_, seat) in self.queue.lock().unwrap().seats.drain(..) {
            seat.send(error("server_restarting", RESTARTING));
        }
        let playing = self.stats().playing();
        tracing::info!(playing, secs = self.cfg.drain_secs, "draining: no new matches; waiting for running ones");
        let until = Instant::now() + Duration::from_secs_f64(self.cfg.drain_secs);
        let every = Duration::from_millis(250);
        while self.stats().playing() > 0 && Instant::now() < until {
            tokio::time::sleep(every).await;
        }
        let left = self.stats().playing();
        if left > 0 {
            tracing::warn!(rooms = left, "drain ran out of time; stopping the matches still playing");
        }
        self.rooms.stop_all();
        let until = Instant::now() + FLUSH_LIMIT;
        while (self.stats().connections.load(Ordering::Relaxed) > 0 || self.stats().playing() > 0) && Instant::now() < until {
            tokio::time::sleep(every).await;
        }
        let last = self.stats().take(self.queued()); // the last minute's counts, before they're lost
        last.log();
        tracing::info!(connections = self.stats().connections.load(Ordering::Relaxed), "drained");
        last
    }

    /// Logs the `stats` line every minute, unless nothing happened.
    pub async fn report_stats(self: Arc<Self>) {
        let mut every = tokio::time::interval_at(Instant::now() + Duration::from_secs(60), Duration::from_secs(60));
        loop {
            every.tick().await;
            let s = self.stats().take(self.queued());
            if !s.idle() {
                s.log();
            }
        }
    }

    /// Hands a new connection to a running room's seat (`resume`); false when the room is
    /// gone or the token isn't one of its seats'.
    async fn rejoin(&self, room_id: &str, token: String, got: u64, out: mpsc::Sender<Out>, inbox: Inbox) -> bool {
        let ok = match self.rooms.get(room_id) {
            Some(room) => {
                let (reply, answer) = oneshot::channel();
                room.send(room::Control::Rejoin { token, got, out, inbox, reply }).await.is_ok()
                    && matches!(tokio::time::timeout(Duration::from_secs(5), answer).await, Ok(Ok(true)))
            }
            None => false,
        };
        if ok { &self.stats().resumed } else { &self.stats().resume_failed }.fetch_add(1, Ordering::Relaxed);
        ok
    }
}

/// Which waiting players to pair, from each one's trophies and seconds waited (in the order
/// they joined): the closest trophies first, then who joined first. Two pair when their
/// trophies differ by at most the window of the one who waited longer.
fn pairs(waiting: &[(i64, f64)]) -> Vec<(usize, usize)> {
    let window = |secs: f64| PAIR_WINDOW + PAIR_WIDEN * secs;
    let mut close = Vec::new();
    for i in 0..waiting.len() {
        for j in i + 1..waiting.len() {
            let gap = (waiting[i].0 - waiting[j].0).abs();
            if gap as f64 <= window(waiting[i].1.max(waiting[j].1)) {
                close.push((gap, i, j));
            }
        }
    }
    close.sort_unstable();
    let mut paired = vec![false; waiting.len()];
    let mut out = Vec::new();
    for (_, i, j) in close {
        if !paired[i] && !paired[j] {
            paired[i] = true;
            paired[j] = true;
            out.push((i, j));
        }
    }
    out
}

/// Removes the account from the connected set when its connection ends, unless a newer
/// connection took its place.
struct Connected(Arc<Lobby>, Uuid, u64);

impl Drop for Connected {
    fn drop(&mut self) {
        self.0.stats().connections.fetch_sub(1, Ordering::Relaxed);
        let mut connected = self.0.connected.lock().unwrap();
        if connected.get(&self.1).is_some_and(|(n, _)| *n == self.2) {
            connected.remove(&self.1);
        }
    }
}

#[derive(Clone)]
struct AppState {
    db: PgPool,
    lobby: Arc<Lobby>,
}

pub fn router(db: PgPool, lobby: Arc<Lobby>) -> Router {
    Router::new().route("/v1/match/ws", get(upgrade)).with_state(AppState { db, lobby })
}

/// Checks the session before the upgrade: a signed-out player gets a plain 401.
async fn upgrade(State(app): State<AppState>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    match crate::api::session_player(&app.db, &headers).await {
        Ok((id, name)) => ws
            .max_message_size(16 * 1024)
            .on_upgrade(move |socket| connection(socket, app.lobby, app.db, id, name))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

fn error(code: &str, message: &str) -> ServerMsg {
    ServerMsg::Error { code: code.into(), message: message.into() }
}

/// Writes one frame; false when the connection failed or the phone stopped reading.
async fn write(socket: &mut WebSocket, m: Message) -> bool {
    matches!(tokio::time::timeout(WRITE_LIMIT, socket.send(m)).await, Ok(Ok(())))
}

async fn send(socket: &mut WebSocket, m: &ServerMsg) -> bool {
    send_numbered(socket, 0, m).await
}

async fn send_numbered(socket: &mut WebSocket, seq: u64, m: &ServerMsg) -> bool {
    write(socket, Message::Text(protocol::to_text(seq, m).into())).await
}

/// One player's connection: reads their messages into the room, writes the room's to them.
/// `name` is the player's display name (what the opponent sees), never the login.
async fn connection(mut socket: WebSocket, lobby: Arc<Lobby>, db: PgPool, id: Uuid, name: String) {
    let (_connected, mut taken_over) = lobby.connect(id);
    let (out_tx, mut out_rx) = mpsc::channel::<Out>(QUEUE);
    let mut to_room: Option<mpsc::Sender<(u64, ClientMsg)>> = None;
    let mut protocol = 0; // the game's, once it joined or resumed
    let mut last_sent = Instant::now();
    let mut heard = Instant::now();
    let mut silent = false;
    let mut ping = tokio::time::interval_at(Instant::now() + PING_EVERY, PING_EVERY);
    let mut bucket = Bucket::new(lobby.cfg.speed);
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                let text = match incoming {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => { // pongs; pings are answered by axum; binary isn't used
                        heard = Instant::now();
                        continue;
                    }
                };
                heard = Instant::now();
                match bucket.take() {
                    Take::Ok => {}
                    Take::Drop => continue,
                    Take::Flood => {
                        lobby.stats().flood.fetch_add(1, Ordering::Relaxed);
                        send(&mut socket, &error("flood", "The game sent too many messages")).await;
                        break;
                    }
                }
                let (seq, msg) = match protocol::from_text(&text) {
                    Ok(m) => m,
                    Err(_) => {
                        send(&mut socket, &error("bad_message", "The game sent a message the server can't read")).await;
                        continue;
                    }
                };
                match (msg, &to_room) {
                    (ClientMsg::JoinQueue { protocol_version, deck }, None) => {
                        if !(OLDEST_PROTOCOL..=PROTOCOL_VERSION).contains(&protocol_version) {
                            send(&mut socket, &error("old_version", "Please update the game to play online")).await;
                            break;
                        }
                        if lobby.draining() {
                            send(&mut socket, &error("server_restarting", RESTARTING)).await;
                            break;
                        }
                        let checked = match Deck::check(&deck.skins) {
                            Ok(d) => d,
                            Err(why) => {
                                send(&mut socket, &error("bad_deck", &why)).await;
                                break;
                            }
                        };
                        let trophies = crate::progress::routes::trophies(&db, id).await;
                        let (in_tx, in_rx) = mpsc::channel(QUEUE);
                        to_room = Some(in_tx);
                        protocol = protocol_version;
                        let db = db.clone();
                        let record: Recorder = Box::new(move |r| Box::pin(crate::progress::routes::record_online_match(db, id, r)));
                        lobby.join(Seat {
                            name: name.clone(),
                            deck_data: deck,
                            deck: checked,
                            protocol,
                            trophies,
                            out: out_tx.clone(),
                            inbox: in_rx,
                            record: Some(record),
                        });
                    }
                    (ClientMsg::Resume { room_id, token, got }, None) => {
                        let (in_tx, in_rx) = mpsc::channel(QUEUE);
                        if !lobby.rejoin(&room_id, token, got, out_tx.clone(), in_rx).await {
                            send(&mut socket, &error("cant_resume", "The match is over")).await;
                            break;
                        }
                        to_room = Some(in_tx);
                        protocol = PROTOCOL_VERSION;
                    }
                    (ClientMsg::JoinQueue { .. } | ClientMsg::Resume { .. }, Some(_)) => {}
                    (m, Some(tx)) => {
                        if tx.send((seq, m)).await.is_err() {
                            break; // the room is gone
                        }
                    }
                    (_, None) => {}
                }
            }
            Some((seq, out)) = out_rx.recv() => {
                let last = matches!(out, ServerMsg::MatchEnd { .. }); // the room saved the result
                if !send_numbered(&mut socket, seq, &out).await || last {
                    break;
                }
                last_sent = Instant::now();
            }
            _ = tokio::time::sleep_until(last_sent + ALIVE_EVERY), if protocol >= 3 => {
                if !send(&mut socket, &ServerMsg::Alive).await {
                    break;
                }
                last_sent = Instant::now();
            }
            _ = ping.tick() => {
                if !write(&mut socket, Message::Ping(Default::default())).await {
                    break;
                }
            }
            _ = tokio::time::sleep_until(heard + SILENT_LIMIT) => {
                tracing::info!("connection went silent; closing it");
                silent = true;
                lobby.stats().silent.fetch_add(1, Ordering::Relaxed);
                break;
            }
            _ = &mut taken_over => {
                lobby.stats().replaced.fetch_add(1, Ordering::Relaxed);
                send(&mut socket, &error("replaced", "You started playing on another device")).await;
                break;
            }
        }
    }
    drop(to_room); // the room hears now that the player is gone, not after the close
    if bucket.dropped > 0 {
        tracing::warn!(dropped = bucket.dropped, "messages over the rate limit");
    }
    if silent {
        write(&mut socket, Message::Close(None)).await; // nobody there to close first
    } else {
        close(socket).await;
    }
}

/// Ends the connection after our last message: the client closes first (the game does on
/// match_end and on errors), and only if it doesn't within a few seconds do we. When the
/// server closes first, Godot can drop the messages that came just before the close.
async fn close(mut socket: WebSocket) {
    let client_closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.recv().await {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {} // anything sent meanwhile no longer matters
            }
        }
    })
    .await;
    if client_closed.is_err() {
        write(&mut socket, Message::Close(None)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_connection_wins() {
        let lobby = Lobby::new(Config::default());
        let id = Uuid::new_v4();
        let (first, mut first_told) = lobby.connect(id);
        assert!(first_told.try_recv().is_err(), "alone: nobody takes over");
        let (second, mut second_told) = lobby.connect(id);
        assert!(first_told.try_recv().is_ok(), "the older connection is told to end");
        drop(first); // its end must not drop the newer connection's place
        assert!(lobby.connected.lock().unwrap().contains_key(&id));
        assert!(second_told.try_recv().is_err());
        let (other, _) = lobby.connect(Uuid::new_v4());
        assert!(second_told.try_recv().is_err(), "another account doesn't take over");
        drop(second);
        drop(other);
        assert!(lobby.connected.lock().unwrap().is_empty());
    }

    #[test]
    fn pairs_by_trophies() {
        // (trophies, seconds waited), in the order they joined.
        assert_eq!(pairs(&[(100, 0.0), (250, 0.0), (290, 0.0)]), [(1, 2)], "the closest");
        assert_eq!(pairs(&[(0, 0.0), (0, 0.0), (0, 0.0), (0, 0.0)]), [(0, 1), (2, 3)], "who joined first");
        assert!(pairs(&[(0, 0.0), (201, 0.0)]).is_empty(), "the window is 200");
        assert_eq!(pairs(&[(0, 4.0), (300, 0.0)]), [(0, 1)], "200 + 25 x 4 s, the longer wait's");
        assert!(pairs(&[(0, 3.9), (300, 3.9)]).is_empty());
        assert_eq!(pairs(&[(0, 0.0), (150, 0.0), (300, 0.0)]), [(0, 1)], "a tie goes to who joined first");
        assert!(pairs(&[(7, 30.0)]).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn too_many_messages_are_dropped_then_closed() {
        let mut b = Bucket::new(1.0);
        for _ in 0..40 {
            assert_eq!(b.take(), Take::Ok, "a burst is fine");
        }
        assert_eq!(b.take(), Take::Drop);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(b.take(), Take::Ok, "a second later, room for 20 more");
        let mut n = 0;
        while b.take() != Take::Flood {
            n += 1;
        }
        assert!((50..=60).contains(&n), "closed after another burst over the limit, not before: {n}");
        // A steady game's pace never comes near it.
        let mut b = Bucket::new(1.0);
        for _ in 0..600 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(b.take(), Take::Ok);
        }
    }
}
