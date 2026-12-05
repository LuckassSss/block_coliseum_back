//! The HTTP API. Every error is JSON: {"error": "<code>", "message": "<text for the player>"}.
//!
//! GET    /healthcheck          200 when the server and its database work
//! POST   /v1/account/register  {login, password} -> 201 Session | 409 login_taken
//! POST   /v1/account/login     {login, password} -> 200 Session | 404 no_account | 401 wrong_password
//! POST   /v1/account/logout    Bearer token -> 204 (ends this session)
//! DELETE /v1/account           Bearer token -> 204 (deletes the account and all its sessions)
//! GET    /v1/match/ws          Bearer token -> WebSocket for online 1 vs 1 (play/protocol.rs)
//! /v1/profile, /v1/quests/..., /v1/missions/claim, /v1/shop/buy, /v1/deck: game progress
//!                              of the signed-in player (progress/routes.rs)
//!
//! Session: {token, login, expires_at (unix seconds)}. The token is sent back as
//! `Authorization: Bearer <token>`; the database keeps only its SHA-256 hash.

use std::time::Duration;

use axum::{
    extract::{rejection::JsonRejection, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower_http::cors::{Any, CorsLayer};
use uuid::Uuid;

pub const MIN_PASSWORD: usize = 8; // characters
pub const MAX_PASSWORD: usize = 72; // bytes: bcrypt ignores anything after the 72nd byte
const BCRYPT_COST: u32 = 12; // ~0.25 s per hash: slow for password guessing, fine for sign-in
const SESSION_DAYS: i32 = 30; // after that the player signs in again

pub fn router(db: PgPool, lobby: std::sync::Arc<crate::play::Lobby>) -> Router {
    Router::new()
        .route("/healthcheck", get(health))
        .route("/v1/account/register", post(register))
        .route("/v1/account/login", post(login))
        .route("/v1/account/logout", post(logout))
        .route("/v1/account", delete(delete_account))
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
    expires_at: i64,
}

async fn health(State(db): State<PgPool>) -> Result<&'static str, ApiError> {
    sqlx::query("SELECT 1").execute(&db).await?;
    Ok("{}")
}

async fn register(
    State(db): State<PgPool>,
    body: Result<Json<Credentials>, JsonRejection>,
) -> Result<(StatusCode, Json<Session>), ApiError> {
    let c = credentials(body)?;
    let hash = blocking(move || bcrypt::hash(c.password, BCRYPT_COST)).await??;
    let id = Uuid::new_v4();
    let added = sqlx::query(
        "INSERT INTO players (id, login, password_hash) VALUES ($1, $2, $3) ON CONFLICT (login) DO NOTHING",
    )
    .bind(id)
    .bind(&c.login)
    .bind(hash)
    .execute(&db)
    .await?
    .rows_affected();
    if added == 0 {
        return Err(ApiError::new(StatusCode::CONFLICT, "login_taken", "This login is already taken"));
    }
    tracing::info!("account created");
    Ok((StatusCode::CREATED, Json(start_session(&db, id, c.login).await?)))
}

async fn login(
    State(db): State<PgPool>,
    body: Result<Json<Credentials>, JsonRejection>,
) -> Result<Json<Session>, ApiError> {
    let c = credentials(body)?;
    let row: Option<(Uuid, String)> =
        sqlx::query_as("SELECT id, password_hash FROM players WHERE login = $1")
            .bind(&c.login)
            .fetch_optional(&db)
            .await?;
    let Some((id, hash)) = row else {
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
    Ok(Json(start_session(&db, id, c.login).await?))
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

async fn start_session(db: &PgPool, player: Uuid, login: String) -> Result<Session, ApiError> {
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
    Ok(Session { token, login, expires_at })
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

/// The signed-in player's id and login, for the match WebSocket.
pub async fn session_player(db: &PgPool, headers: &HeaderMap) -> Result<(Uuid, String), ApiError> {
    let expired = || ApiError::new(StatusCode::UNAUTHORIZED, "signed_out", "Please sign in again");
    let token = bearer(headers).ok_or_else(expired)?;
    sqlx::query_as(
        "SELECT p.id, p.login FROM sessions s JOIN players p ON p.id = s.player_id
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

/// bcrypt takes a quarter of a second of CPU: keep it off the threads that serve requests.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, ApiError> {
    Ok(tokio::task::spawn_blocking(f).await?)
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
    use super::check_form;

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
