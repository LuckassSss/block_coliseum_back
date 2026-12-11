//! Online 1 vs 1: the WebSocket at GET /v1/match/ws, the queue, and match rooms.
//!
//! A player connects with their session (`Authorization: Bearer <token>`, like the HTTP
//! API) and sends join_queue with their deck. With ENABLE_BOT_MATCHMAKING on, a server
//! bot takes the other seat after BOT_DELAY_MS; otherwise the next player to join does.
//! One connection per account, one match per connection. See protocol.rs for messages.
//!
//! Settings, from the environment:
//!   ENABLE_BOT_MATCHMAKING  true   play against a server bot (false: wait for a second player)
//!   BOT_STAGE               10     the bot plays like this campaign stage (1..50)
//!   BOT_DELAY_MS            1500   "searching" time before the bot joins
//!   ONLINE_GEM_PASSIVES     false  gem skins' passives in online matches
//!   MATCH_START_IN          3      seconds between match_start and play (the VS screen)
//!   MATCH_MAX_SECS          600    game seconds before the higher score wins
//!   MATCH_SPEED             1      debug only: boards run this many times faster

pub mod protocol;
pub mod room;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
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
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::sim::Deck;
use protocol::{ClientMsg, DeckData, ServerMsg, TrophyChange, PROTOCOL_VERSION};

/// Saves a player's match result (trophies, online_played) once the room decided it, even
/// when they already left; answers their trophies, or None when it couldn't be saved.
pub type Recorder = Box<
    dyn FnOnce(crate::sim::Outcome) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<TrophyChange>> + Send>>
        + Send,
>;

/// Messages a slow connection may have waiting before it counts as gone.
const QUEUE: usize = 256;

#[derive(Clone, Debug)]
pub struct Config {
    pub bots: bool,
    pub bot_stage: u32,
    pub bot_delay: Duration,
    pub gem_passives: bool,
    /// Real seconds from match_start until play begins: both games show the VS screen.
    pub start_in: f64,
    pub max_secs: f64,
    pub speed: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            bots: true,
            bot_stage: 10,
            bot_delay: Duration::from_millis(1500),
            gem_passives: false,
            start_in: 3.0,
            max_secs: 600.0,
            speed: 1.0,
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
            bot_stage: var::<u32>("BOT_STAGE").unwrap_or(d.bot_stage).clamp(1, 50),
            bot_delay: var("BOT_DELAY_MS").map(Duration::from_millis).unwrap_or(d.bot_delay),
            gem_passives: var("ONLINE_GEM_PASSIVES").unwrap_or(d.gem_passives),
            start_in: var::<f64>("MATCH_START_IN").unwrap_or(d.start_in).clamp(0.0, 10.0),
            max_secs: var::<f64>("MATCH_MAX_SECS").unwrap_or(d.max_secs).clamp(10.0, 3600.0),
            speed: var::<f64>("MATCH_SPEED").unwrap_or(d.speed).clamp(0.25, 16.0),
        }
    }
}

/// A player waiting for, or playing, a match: their connection's two channels.
pub struct Seat {
    pub name: String,
    /// Checked with `Deck::check` before the player joins the queue.
    pub deck_data: DeckData,
    pub out: mpsc::Sender<ServerMsg>,
    pub inbox: mpsc::Receiver<ClientMsg>,
    /// None in tests: nothing is saved.
    pub record: Option<Recorder>,
}

impl Seat {
    /// Queues a message; false when the connection is gone or too far behind.
    pub fn send(&self, m: ServerMsg) -> bool {
        self.out.try_send(m).is_ok()
    }
}

pub struct Lobby {
    pub cfg: Config,
    waiting: Mutex<Option<Seat>>,
    connected: Mutex<HashSet<Uuid>>,
}

impl Lobby {
    pub fn new(cfg: Config) -> Arc<Lobby> {
        Arc::new(Lobby { cfg, waiting: Mutex::new(None), connected: Mutex::new(HashSet::new()) })
    }

    /// Puts a player in the queue: a bot joins after a moment, or the next player does.
    pub fn join(self: &Arc<Self>, seat: Seat) {
        seat.send(ServerMsg::Queued { bots: self.cfg.bots });
        if self.cfg.bots {
            let cfg = self.cfg.clone();
            tokio::spawn(async move {
                tokio::time::sleep(cfg.bot_delay).await;
                if !seat.out.is_closed() {
                    room::start(cfg, seat, None);
                }
            });
            return;
        }
        let mut waiting = self.waiting.lock().unwrap();
        match waiting.take() {
            Some(first) if !first.out.is_closed() => {
                room::start(self.cfg.clone(), first, Some(seat));
            }
            _ => *waiting = Some(seat),
        }
    }
}

/// Removes the account from the connected set when its connection ends.
struct Connected(Arc<Lobby>, Uuid);

impl Drop for Connected {
    fn drop(&mut self) {
        self.0.connected.lock().unwrap().remove(&self.1);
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
        Ok((id, login)) => ws
            .max_message_size(16 * 1024)
            .on_upgrade(move |socket| connection(socket, app.lobby, app.db, id, login))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

fn error(code: &str, message: &str) -> ServerMsg {
    ServerMsg::Error { code: code.into(), message: message.into() }
}

async fn send(socket: &mut WebSocket, m: &ServerMsg) -> bool {
    let text = serde_json::to_string(m).expect("messages serialize");
    socket.send(Message::Text(text.into())).await.is_ok()
}

/// One player's connection: reads their messages into the room, writes the room's to them.
async fn connection(mut socket: WebSocket, lobby: Arc<Lobby>, db: PgPool, id: Uuid, login: String) {
    if !lobby.connected.lock().unwrap().insert(id) {
        send(&mut socket, &error("already_playing", "You are already in a match on another device")).await;
        close(socket).await;
        return;
    }
    let _connected = Connected(lobby.clone(), id);
    let (out_tx, mut out_rx) = mpsc::channel::<ServerMsg>(QUEUE);
    let mut to_room: Option<mpsc::Sender<ClientMsg>> = None;
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                let text = match incoming {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => continue, // pings are answered by axum; binary isn't used
                };
                let msg = match serde_json::from_str::<ClientMsg>(&text) {
                    Ok(m) => m,
                    Err(_) => {
                        send(&mut socket, &error("bad_message", "The game sent a message the server can't read")).await;
                        continue;
                    }
                };
                match (msg, &to_room) {
                    (ClientMsg::JoinQueue { protocol_version, deck }, None) => {
                        if protocol_version != PROTOCOL_VERSION {
                            send(&mut socket, &error("old_version", "Please update the game to play online")).await;
                            break;
                        }
                        if let Err(why) = Deck::check(&deck.skins) {
                            send(&mut socket, &error("bad_deck", &why)).await;
                            break;
                        }
                        let (in_tx, in_rx) = mpsc::channel(QUEUE);
                        to_room = Some(in_tx);
                        let db = db.clone();
                        let record: Recorder = Box::new(move |r| Box::pin(crate::progress::routes::record_online_match(db, id, r)));
                        lobby.join(Seat { name: login.clone(), deck_data: deck, out: out_tx.clone(), inbox: in_rx, record: Some(record) });
                    }
                    (ClientMsg::JoinQueue { .. }, Some(_)) => {}
                    (m, Some(tx)) => {
                        if tx.send(m).await.is_err() {
                            break; // the room is gone
                        }
                    }
                    (_, None) => {}
                }
            }
            Some(out) = out_rx.recv() => {
                let last = matches!(out, ServerMsg::MatchEnd { .. }); // the room saved the result
                if !send(&mut socket, &out).await || last {
                    break;
                }
            }
        }
    }
    close(socket).await;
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
        let _ = socket.send(Message::Close(None)).await;
    }
}
