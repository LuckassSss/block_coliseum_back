//! The HTTP API. Every error is JSON: {"error": "<code>", "message": "<text for the player>"}.
//!
//! GET    /healthcheck          200 when the server and its database work
//! POST   /v1/account/register  {login, password} -> 201 Session | 409 login_taken
//! POST   /v1/account/login     {login, password} -> 200 Session | 404 no_account | 401 wrong_password
//! POST   /v1/account/logout    Bearer token -> 204 (ends this session)
//! DELETE /v1/account           Bearer token -> 204 (deletes the account and all its sessions)
//! GET    /v1/account           Bearer token -> Account
//! PUT    /v1/account/name      {name} -> Account | 400 invalid | 409 name_taken | 429 rename_too_soon
//! GET    /v1/match/ws          Bearer token -> WebSocket for online 1 vs 1 (play/protocol.rs)
//! /v1/profile, /v1/quests/..., /v1/missions/claim, /v1/shop/buy, /v1/deck: game progress
//!                              of the signed-in player (progress/routes.rs)
//!
//! Session: {token, login, name, expires_at (unix seconds)}. The token is sent back as
//! `Authorization: Bearer <token>`; the database keeps only its SHA-256 hash.
//! Account: {login, name, rename_at (unix seconds; 0 = the name can be changed now)}.
//! `name` is the display name (names.rs), the only name other players see. A new account
//! gets "Player 123456"; the player changes it once every 30 days, the first change free.
//!
//! Sign-in and register are limited per client address: LOGIN_PER_MIN (default 10) and
//! REGISTER_PER_HOUR (default 5) from the environment, 0 for no limit. Over it: 429
//! too_many_attempts. The address is the one Caddy reports in X-Forwarded-For; requests
//! that don't come through a proxy, from this machine or its local network (tests, a phone
//! on the Wi-Fi), have no limit. At most HASHING_AT_ONCE passwords are hashed at a time, so
//! a flood of sign-ins can't take the CPU from running matches.

use std::{
    collections::HashMap,
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use axum::{
    extract::{rejection::JsonRejection, ConnectInfo, FromRequestParts, State},
    http::{header, request::Parts, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::{sync::Semaphore, time::Instant};
use tower_http::cors::{Any, CorsLayer};
use uuid::Uuid;

use crate::names;

pub const MIN_PASSWORD: usize = 8; // characters
pub const MAX_PASSWORD: usize = 72; // bytes: bcrypt ignores anything after the 72nd byte
const BCRYPT_COST: u32 = 12; // ~0.25 s per hash: slow for password guessing, fine for sign-in
const SESSION_DAYS: i32 = 30; // after that the player signs in again
/// How long a sign-in waits for its turn to hash before the server says it's busy.
const HASHING_WAIT: Duration = Duration::from_secs(10);

pub fn router(db: PgPool, lobby: std::sync::Arc<crate::play::Lobby>) -> Router {
    Router::new()
        .route("/healthcheck", get(health))
        .route("/v1/account/register", post(register))
        .route("/v1/account/login", post(login))
        .route("/v1/account/logout", post(logout))
        .route("/v1/account", delete(delete_account).get(account))
        .route("/v1/account/name", put(rename))
        .with_state(db.clone())
        .merge(crate::progress::routes::router(db.clone()))
        .merge(crate::play::router(db, lobby))
        // The delete-account web page (pp_docs, on GitHub Pages) calls the API from a browser.
        // Allowing every origin is safe: sign-in uses a Bearer token, never cookies.
        .layer(CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers(Any))
}

#[derive(Deserialize)]
struct Credentials {
    login: String,
    password: String,
}

#[derive(Serialize)]
struct Session {
    token: String,
    login: String,
    name: String,
    expires_at: i64,
}

#[derive(Serialize, sqlx::FromRow)]
struct Account {
    login: String,
    name: String,
    rename_at: i64,
}

#[derive(Deserialize)]
struct NewName {
    name: String,
}

async fn health(State(db): State<PgPool>) -> Result<&'static str, ApiError> {
    sqlx::query("SELECT 1").execute(&db).await?;
    Ok("{}")
}

async fn register(
    State(db): State<PgPool>,
    addr: ClientAddr,
    body: Result<Json<Credentials>, JsonRejection>,
) -> Result<(StatusCode, Json<Session>), ApiError> {
    if !limits().register.allow(addr) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "Too many new accounts from this network. Try again later",
        ));
    }
    let c = credentials(body)?;
    let hash = blocking(move || bcrypt::hash(c.password, BCRYPT_COST)).await??;
    let id = Uuid::new_v4();
    // A generated name: another number when it's taken (rare: 900 000 of them).
    let mut tries = 0;
    let name = loop {
        let name = names::generated();
        // The profile row too, so progress requests find it (one statement: both or neither).
        let added = sqlx::query(
            "WITH p AS (INSERT INTO players (id, login, password_hash, name, name_key) VALUES ($1, $2, $3, $4, $5)
                        ON CONFLICT (login) DO NOTHING RETURNING id)
             INSERT INTO profiles (player_id) SELECT id FROM p",
        )
        .bind(id)
        .bind(&c.login)
        .bind(&hash)
        .bind(&name)
        .bind(names::key(&name))
        .execute(&db)
        .await;
        match added {
            Ok(done) if done.rows_affected() == 0 => {
                return Err(ApiError::new(StatusCode::CONFLICT, "login_taken", "This login is already taken"));
            }
            Ok(_) => break name,
            Err(e) if name_clash(&e) && tries < 10 => tries += 1,
            Err(e) => return Err(e.into()),
        }
    };
    tracing::info!("account created");
    Ok((StatusCode::CREATED, Json(start_session(&db, id, c.login, name).await?)))
}

/// The error is the display name's unique index: someone has that name (or one that looks like it).
fn name_clash(e: &sqlx::Error) -> bool {
    e.as_database_error().and_then(|d| d.constraint()) == Some("players_name_key")
}

async fn login(
    State(db): State<PgPool>,
    addr: ClientAddr,
    body: Result<Json<Credentials>, JsonRejection>,
) -> Result<Json<Session>, ApiError> {
    if !limits().login.allow(addr) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "Too many sign-in attempts. Wait a minute and try again",
        ));
    }
    let c = credentials(body)?;
    let row: Option<(Uuid, String, String)> =
        sqlx::query_as("SELECT id, password_hash, name FROM players WHERE login = $1")
            .bind(&c.login)
            .fetch_optional(&db)
            .await?;
    let Some((id, hash, name)) = row else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no_account",
            "No account with this login. Tap CREATE ACCOUNT",
        ));
    };
    let password = c.password;
    if !blocking(move || bcrypt::verify(password, &hash).unwrap_or(false)).await? {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "wrong_password", "Wrong login or password"));
    }
    Ok(Json(start_session(&db, id, c.login, name).await?))
}

/// When the name can be changed again: 0 = now (never changed, or long enough ago).
const RENAME_AT: &str = "COALESCE(floor(extract(epoch FROM renamed_at + make_interval(days => $2)))::bigint, 0)";

async fn account(State(db): State<PgPool>, headers: HeaderMap) -> Result<Json<Account>, ApiError> {
    let id = signed_in_player(&db, &headers).await?;
    Ok(Json(account_of(&db, id).await?))
}

async fn account_of(db: &PgPool, id: Uuid) -> Result<Account, ApiError> {
    let a: Account = sqlx::query_as(&format!("SELECT login, name, {RENAME_AT} AS rename_at FROM players WHERE id = $1"))
        .bind(id)
        .bind(names::RENAME_DAYS)
        .fetch_one(db)
        .await?;
    Ok(Account { rename_at: future(a.rename_at), ..a })
}

async fn rename(
    State(db): State<PgPool>,
    headers: HeaderMap,
    body: Result<Json<NewName>, JsonRejection>,
) -> Result<Json<Account>, ApiError> {
    let id = signed_in_player(&db, &headers).await?;
    let Json(new) = body.map_err(|_| ApiError::invalid("Send the name as JSON"))?;
    let name = names::clean(&new.name).map_err(ApiError::invalid)?;
    let now = account_of(&db, id).await?;
    if name == now.name {
        return Ok(Json(now)); // nothing to change; the clock doesn't start
    }
    if now.rename_at > 0 {
        return Err(too_soon(now.rename_at));
    }
    // The WHERE checks the time again, so two changes sent at once can't both pass.
    let changed: Result<Option<Account>, _> = sqlx::query_as(&format!(
        "UPDATE players SET name = $3, name_key = $4, renamed_at = now()
         WHERE id = $1 AND (renamed_at IS NULL OR renamed_at <= now() - make_interval(days => $2))
         RETURNING login, name, {RENAME_AT} AS rename_at"
    ))
    .bind(id)
    .bind(names::RENAME_DAYS)
    .bind(&name)
    .bind(names::key(&name))
    .fetch_optional(&db)
    .await;
    match changed {
        Ok(Some(a)) => {
            tracing::info!("display name changed");
            Ok(Json(a))
        }
        Ok(None) => Err(too_soon(unix_now() + 1)),
        Err(e) if name_clash(&e) => {
            Err(ApiError::new(StatusCode::CONFLICT, "name_taken", "This name is taken. Try another"))
        }
        Err(e) => Err(e.into()),
    }
}

fn too_soon(at: i64) -> ApiError {
    let days = ((at - unix_now()) as f64 / 86_400.0).ceil().max(1.0) as i64;
    let when = if days == 1 { "tomorrow".to_string() } else { format!("in {days} days") };
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rename_too_soon", format!("You can change your name again {when}"))
}

/// A time that has passed counts as now (0).
fn future(at: i64) -> i64 {
    if at > unix_now() { at } else { 0 }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

async fn logout(State(db): State<PgPool>, headers: HeaderMap) -> Result<StatusCode, ApiError> {
    if let Some(token) = bearer(&headers) {
        sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
            .bind(token_hash(token))
            .execute(&db)
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_account(State(db): State<PgPool>, headers: HeaderMap) -> Result<StatusCode, ApiError> {
    let id = signed_in_player(&db, &headers).await?;
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM players WHERE id = $1").bind(id).execute(&mut *tx).await?;
    // An account imported from Nakama still has its row in Nakama's old table: delete that too.
    let nakama_table: bool = sqlx::query_scalar("SELECT to_regclass('public.users') IS NOT NULL")
        .fetch_one(&mut *tx)
        .await?;
    if nakama_table {
        sqlx::query("DELETE FROM users WHERE id = $1").bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    tracing::info!("account deleted");
    Ok(StatusCode::NO_CONTENT)
}

/// Runs forever: removes expired sessions once an hour.
pub async fn remove_expired_sessions(db: PgPool) {
    let mut every_hour = tokio::time::interval(Duration::from_secs(3600));
    loop {
        every_hour.tick().await;
        if let Err(e) = sqlx::query("DELETE FROM sessions WHERE expires_at < now()").execute(&db).await {
            tracing::warn!("removing expired sessions failed: {e}");
        }
    }
}

/// The request's login (trimmed, lowercase) and password, checked by the same rules as the game.
fn credentials(body: Result<Json<Credentials>, JsonRejection>) -> Result<Credentials, ApiError> {
    let Json(mut c) =
        body.map_err(|_| ApiError::invalid("Send login and password as JSON"))?;
    c.login = c.login.trim().to_lowercase();
    check_form(&c.login, &c.password)?;
    Ok(c)
}

fn check_form(login: &str, password: &str) -> Result<(), ApiError> {
    let login_ok = (3..=20).contains(&login.len())
        && login.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !login_ok {
        return Err(ApiError::invalid("Login: 3 to 20 letters, digits or _"));
    }
    if password.chars().count() < MIN_PASSWORD {
        return Err(ApiError::invalid(format!("Password needs at least {MIN_PASSWORD} characters")));
    }
    if password.len() > MAX_PASSWORD {
        return Err(ApiError::invalid("Password is too long"));
    }
    Ok(())
}

async fn start_session(db: &PgPool, player: Uuid, login: String, name: String) -> Result<Session, ApiError> {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token = hex::encode(bytes);
    let expires_at: i64 = sqlx::query_scalar(
        "INSERT INTO sessions (token_hash, player_id, expires_at)
         VALUES ($1, $2, now() + make_interval(days => $3))
         RETURNING extract(epoch FROM expires_at)::bigint",
    )
    .bind(token_hash(&token))
    .bind(player)
    .bind(SESSION_DAYS)
    .fetch_one(db)
    .await?;
    Ok(Session { token, login, name, expires_at })
}

pub(crate) async fn signed_in_player(db: &PgPool, headers: &HeaderMap) -> Result<Uuid, ApiError> {
    let expired = || ApiError::new(StatusCode::UNAUTHORIZED, "signed_out", "Please sign in again");
    let token = bearer(headers).ok_or_else(expired)?;
    sqlx::query_scalar("SELECT player_id FROM sessions WHERE token_hash = $1 AND expires_at > now()")
        .bind(token_hash(token))
        .fetch_optional(db)
        .await?
        .ok_or_else(expired)
}

/// The signed-in player's id and display name, for the match WebSocket.
pub async fn session_player(db: &PgPool, headers: &HeaderMap) -> Result<(Uuid, String), ApiError> {
    let expired = || ApiError::new(StatusCode::UNAUTHORIZED, "signed_out", "Please sign in again");
    let token = bearer(headers).ok_or_else(expired)?;
    sqlx::query_as(
        "SELECT p.id, p.name FROM sessions s JOIN players p ON p.id = s.player_id
         WHERE s.token_hash = $1 AND s.expires_at > now()",
    )
    .bind(token_hash(token))
    .fetch_optional(db)
    .await?
    .ok_or_else(expired)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// bcrypt takes a quarter of a second of CPU: keep it off the threads that serve requests,
/// and run only a few at once (half the CPUs), so matches keep theirs.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, ApiError> {
    static HASHING_AT_ONCE: OnceLock<Semaphore> = OnceLock::new();
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    let turn = HASHING_AT_ONCE.get_or_init(|| Semaphore::new((cpus / 2).max(1)));
    let Ok(Ok(_permit)) = tokio::time::timeout(HASHING_WAIT, turn.acquire()).await else {
        return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "busy", "The server is busy. Try again in a minute"));
    };
    Ok(tokio::task::spawn_blocking(f).await?)
}

/// Where a request came from, for the sign-in limits. None: not through a proxy, from this
/// machine or its local network (no limits).
pub struct ClientAddr(Option<IpAddr>);

impl<S: Send + Sync> FromRequestParts<S> for ClientAddr {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
        Ok(ClientAddr(peer.and_then(|p| client_addr(p, &parts.headers))))
    }
}

/// The client's address: the peer's own when it comes from the internet; from a local
/// peer (Caddy, in production), the last X-Forwarded-For entry, the one Caddy wrote.
fn client_addr(peer: IpAddr, headers: &HeaderMap) -> Option<IpAddr> {
    if !is_local(peer) {
        return Some(peer);
    }
    let forwarded = headers.get_all("x-forwarded-for").iter().last()?.to_str().ok()?;
    forwarded.rsplit(',').next()?.trim().parse().ok()
}

fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local(IpAddr::V4(v4)),
            None => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80,
        },
    }
}

/// A token bucket per client address: `count` attempts, one more back every window / count.
struct Limiter {
    count: f64,
    window: Duration,
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

impl Limiter {
    /// count 0: no limit.
    fn new(count: u32, window: Duration) -> Limiter {
        Limiter { count: count as f64, window, buckets: Mutex::new(HashMap::new()) }
    }

    fn allow(&self, addr: ClientAddr) -> bool {
        let Some(ip) = addr.0 else { return true };
        if self.count == 0.0 {
            return true;
        }
        // One IPv6 home or phone gets a whole /64: count it as one address.
        let key = match ip {
            IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into()),
            v4 => v4,
        };
        let rate = self.count / self.window.as_secs_f64();
        let now = Instant::now();
        let mut buckets = self.buckets.lock().unwrap();
        if buckets.len() > 10_000 {
            // Forget addresses whose bucket filled up again.
            buckets.retain(|_, (left, at)| *left + now.duration_since(*at).as_secs_f64() * rate < self.count);
        }
        let (left, at) = buckets.entry(key).or_insert((self.count, now));
        *left = (*left + now.duration_since(*at).as_secs_f64() * rate).min(self.count);
        *at = now;
        if *left >= 1.0 {
            *left -= 1.0;
            true
        } else {
            false
        }
    }
}

struct Limits {
    login: Limiter,
    register: Limiter,
}

fn limits() -> &'static Limits {
    static LIMITS: OnceLock<Limits> = OnceLock::new();
    LIMITS.get_or_init(|| {
        let var = |name: &str, default: u32| std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default);
        Limits {
            login: Limiter::new(var("LOGIN_PER_MIN", 10), Duration::from_secs(60)),
            register: Limiter::new(var("REGISTER_PER_HOUR", 5), Duration::from_secs(3600)),
        }
    })
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }

    #[cfg(test)]
    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid", message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({ "error": self.code, "message": self.message });
        (self.status, Json(body)).into_response()
    }
}

/// Anything unexpected (database down, a bug): log it, tell the player only that it failed.
impl<E: std::fmt::Display> From<E> for ApiError {
    fn from(e: E) -> Self {
        tracing::error!("{e}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "The server has a problem. Please try again later",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_address_is_caddys_word_only_from_a_local_peer() {
        let mut h = HeaderMap::new();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(client_addr(ip("8.8.8.8"), &h), Some(ip("8.8.8.8")), "from the internet: the peer");
        assert_eq!(client_addr(ip("172.18.0.3"), &h), None, "local, no proxy: no limit");
        h.insert("x-forwarded-for", "1.2.3.4, 5.6.7.8".parse().unwrap());
        assert_eq!(client_addr(ip("172.18.0.3"), &h), Some(ip("5.6.7.8")), "through Caddy: the entry it added");
        assert_eq!(client_addr(ip("8.8.8.8"), &h), Some(ip("8.8.8.8")), "nobody else can pick their address");
        assert_eq!(client_addr(ip("::ffff:127.0.0.1"), &h), Some(ip("5.6.7.8")));
    }

    #[tokio::test(start_paused = true)]
    async fn attempts_are_limited_per_address() {
        let l = Limiter::new(10, Duration::from_secs(60));
        let a = || ClientAddr(Some("1.2.3.4".parse().unwrap()));
        for _ in 0..10 {
            assert!(l.allow(a()));
        }
        assert!(!l.allow(a()), "the 11th in a minute");
        assert!(l.allow(ClientAddr(Some("1.2.3.5".parse().unwrap()))), "another address");
        assert!(l.allow(ClientAddr(None)), "local: no limit");
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(l.allow(a()), "one more every 6 s");
        assert!(!l.allow(a()));
        // A whole IPv6 /64 is one address.
        let v6 = |s: &str| ClientAddr(Some(s.parse().unwrap()));
        for i in 0..10 {
            assert!(l.allow(v6(&format!("2001:db8::{i}"))));
        }
        assert!(!l.allow(v6("2001:db8::ffff")));
        assert!(Limiter::new(0, Duration::from_secs(60)).allow(a()), "0: no limit");
    }

    #[test]
    fn form_rules() {
        assert!(check_form("player_1", "secret123").is_ok());
        assert!(check_form("ab", "secret123").is_err());
        assert!(check_form(&"a".repeat(21), "secret123").is_err());
        assert!(check_form("bad name", "secret123").is_err());
        assert!(check_form("Upper", "secret123").is_err());
        assert!(check_form("player_1", "short").is_err());
        assert!(check_form("player_1", &"x".repeat(72)).is_ok());
        assert!(check_form("player_1", &"x".repeat(73)).is_err());
        assert!(check_form("player_1", "пароль12").is_ok()); // 8 characters, 16 bytes
    }
}
