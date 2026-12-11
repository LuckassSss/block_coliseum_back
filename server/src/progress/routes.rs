//! The progress API. Every request reads the player's profile row with FOR UPDATE, so two
//! requests of one player run one after the other, applies one change (mod.rs) and writes
//! the profile, ledger rows, items and reports in the same transaction.
//!
//! GET  /v1/profile                  -> {profile}
//! POST /v1/profile/sync             {reports: [Report]} -> {profile, reports: [{id, result, coins, message}]}
//! POST /v1/quests/main/claim        {n} -> {profile, paid}
//! POST /v1/quests/daily/claim       {slot} -> {profile, paid}
//! POST /v1/quests/daily/bonus       -> {profile, paid}
//! POST /v1/missions/claim           {stat, tier} -> {profile, paid}
//! POST /v1/shop/buy                 {item} -> {profile, paid}
//! PUT  /v1/deck                     {skins, board} -> {profile}   (edits the active preset)
//! PUT  /v1/deck/active              {preset} -> {profile}
//! POST /v1/profile/import           {Import} -> {profile, paid, clamped: [field]}
//!
//! Import takes the phone's local progress into an empty account, once (409 not_empty or
//! already_imported otherwise), clamping what couldn't have been earned.
//!
//! A claim names what it claims (main quest n, mission tier), so a claim sent again after
//! a lost answer gets 409 already_claimed instead of claiming the next one.
//! Report results: "applied", "duplicate" (sent before) or "refused" (with a message);
//! the game drops all three from its queue.

use std::collections::HashSet;

use axum::{
    extract::{rejection::JsonRejection, State},
    http::HeaderMap,
    routing::{get, post, put},
    Json, Router,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{types::Json as Jsonb, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{limits, today, Changes, DailyQuest, Import, Profile, Report};
use crate::play::protocol::TrophyChange;
use crate::sim::{content, Outcome};
use crate::api::{signed_in_player, ApiError};

pub fn router(db: PgPool) -> Router {
    Router::new()
        .route("/v1/profile", get(profile))
        .route("/v1/profile/sync", post(sync))
        .route("/v1/quests/main/claim", post(claim_main))
        .route("/v1/quests/daily/claim", post(claim_daily))
        .route("/v1/quests/daily/bonus", post(claim_daily_bonus))
        .route("/v1/missions/claim", post(claim_mission))
        .route("/v1/shop/buy", post(buy))
        .route("/v1/deck", put(set_deck))
        .route("/v1/deck/active", put(select_deck))
        .route("/v1/profile/import", post(import))
        .with_state(db)
}

fn body<T: DeserializeOwned>(b: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    b.map(|Json(t)| t).map_err(|e| ApiError::invalid(format!("Bad request: {}", e.body_text())))
}

type Row = (
    i64,
    i64,
    i32,
    i32,
    Jsonb<std::collections::BTreeMap<String, usize>>,
    Jsonb<std::collections::BTreeMap<String, i64>>,
    Jsonb<Vec<String>>,
    String,
    Option<String>,
    Jsonb<Vec<DailyQuest>>,
    bool,
    bool,
    i64,
    Jsonb<Vec<Vec<String>>>,
    i16,
    i32,
);

/// The player's profile, locked until the transaction ends; made on first use.
async fn load(tx: &mut Transaction<'_, Postgres>, player: Uuid) -> Result<(Profile, i64), ApiError> {
    sqlx::query("INSERT INTO profiles (player_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(player)
        .execute(&mut **tx)
        .await?;
    let r: Row = sqlx::query_as(
        "SELECT coins, gems, beaten, main_claimed, mission_tiers, stats, deck, board_skin,
                daily_date::text, daily, daily_bonus, imported_at IS NOT NULL, version,
                decks, active_deck, trophies
         FROM profiles WHERE player_id = $1 FOR UPDATE",
    )
    .bind(player)
    .fetch_one(&mut **tx)
    .await?;
    let owned: Vec<String> = sqlx::query_scalar("SELECT item FROM owned_items WHERE player_id = $1 ORDER BY created_at, item")
        .bind(player)
        .fetch_all(&mut **tx)
        .await?;
    let (decks, active_deck) = Profile::stored_decks(r.6 .0, r.13 .0, r.14.max(0) as usize);
    let p = Profile {
        coins: r.0,
        gems: r.1,
        beaten: r.2 as usize,
        main_claimed: r.3 as usize,
        mission_tiers: r.4 .0,
        stats: r.5 .0,
        decks,
        active_deck,
        board: r.7,
        daily_date: r.8,
        daily: r.9 .0,
        daily_bonus: r.10,
        owned,
        imported: r.11,
        trophies: r.15 as i64,
    };
    Ok((p, r.12))
}

/// Writes the profile and what changed with it; returns the new version.
async fn save(tx: &mut Transaction<'_, Postgres>, player: Uuid, p: &Profile, ch: &Changes) -> Result<i64, ApiError> {
    let version: i64 = sqlx::query_scalar(
        "UPDATE profiles SET coins = $2, gems = $3, beaten = $4, main_claimed = $5, mission_tiers = $6,
                stats = $7, deck = $8, board_skin = $9, daily_date = $10::date, daily = $11,
                daily_bonus = $12, imported_at = CASE WHEN $13 THEN COALESCE(imported_at, now()) END,
                decks = $14, active_deck = $15,
                version = version + 1, updated_at = now()
         WHERE player_id = $1 RETURNING version",
    )
    .bind(player)
    .bind(p.coins)
    .bind(p.gems)
    .bind(p.beaten as i32)
    .bind(p.main_claimed as i32)
    .bind(Jsonb(&p.mission_tiers))
    .bind(Jsonb(&p.stats))
    .bind(Jsonb(p.deck()))
    .bind(&p.board)
    .bind(&p.daily_date)
    .bind(Jsonb(&p.daily))
    .bind(p.daily_bonus)
    .bind(p.imported)
    .bind(Jsonb(&p.decks))
    .bind(p.active_deck as i16)
    .fetch_one(&mut **tx)
    .await?;
    for e in &ch.ledger {
        sqlx::query(
            "INSERT INTO ledger (player_id, reason, coins, gems, coins_after, gems_after) VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(player)
        .bind(&e.reason)
        .bind(e.coins)
        .bind(e.gems)
        .bind(e.coins_after)
        .bind(e.gems_after)
        .execute(&mut **tx)
        .await?;
    }
    for (item, source) in &ch.items {
        sqlx::query("INSERT INTO owned_items (player_id, item, source) VALUES ($1, $2, $3)")
            .bind(player)
            .bind(item)
            .bind(source)
            .execute(&mut **tx)
            .await?;
    }
    Ok(version)
}

/// Runs one change on the signed-in player's profile: today's quests first, then `f`.
/// Nothing is saved when `f` refuses. Answers {profile, paid}.
async fn change(
    db: &PgPool,
    headers: &HeaderMap,
    f: impl FnOnce(&mut Profile, &mut Changes) -> Result<(), ApiError>,
) -> Result<Json<Value>, ApiError> {
    let player = signed_in_player(db, headers).await?;
    let mut tx = db.begin().await?;
    let (mut p, mut version) = load(&mut tx, player).await?;
    let before = p.clone();
    let day = today();
    p.refresh_daily(day);
    let mut ch = Changes::default();
    f(&mut p, &mut ch)?;
    if p != before {
        version = save(&mut tx, player, &p, &ch).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "profile": p.view(day, version), "paid": ch.paid() })))
}

async fn profile(State(db): State<PgPool>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let Json(mut v) = change(&db, &headers, |_, _| Ok(())).await?;
    v.as_object_mut().map(|o| o.remove("paid"));
    Ok(Json(v))
}

#[derive(Deserialize)]
struct SyncBody {
    reports: Vec<Report>,
}

#[derive(Serialize)]
struct ReportResult {
    id: String,
    result: &'static str,
    coins: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

/// Applies campaign reports in the order sent (a win opens the next stage for the
/// report after it). A report seen before is a duplicate; an impossible one is refused.
async fn sync(
    State(db): State<PgPool>,
    headers: HeaderMap,
    b: Result<Json<SyncBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let reports = body(b)?.reports;
    if reports.len() > limits::REPORTS_PER_SYNC {
        return Err(ApiError::invalid(format!("At most {} reports at a time", limits::REPORTS_PER_SYNC)));
    }
    let player = signed_in_player(&db, &headers).await?;
    let mut tx = db.begin().await?;
    let (mut p, mut version) = load(&mut tx, player).await?;
    let before = p.clone();
    let ids: Vec<Uuid> = reports.iter().filter_map(|r| Uuid::parse_str(&r.id).ok()).collect();
    let mut seen: HashSet<Uuid> =
        sqlx::query_scalar("SELECT id FROM reports WHERE player_id = $1 AND id = ANY($2)")
            .bind(player)
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    let day = today();
    p.refresh_daily(day);
    let mut ch = Changes::default();
    let mut results = Vec::new();
    let mut applied = Vec::new();
    for r in &reports {
        let id = Uuid::parse_str(&r.id).ok();
        let (result, coins, message) = if id.is_some_and(|id| !seen.insert(id)) {
            ("duplicate", 0, None)
        } else {
            match p.apply_report(&mut ch, r) {
                Ok(coins) => {
                    applied.push((id.expect("checked"), r));
                    ("applied", coins, None)
                }
                Err(why) => ("refused", 0, Some(why)),
            }
        };
        results.push(ReportResult { id: r.id.clone(), result, coins, message });
    }
    if p != before {
        version = save(&mut tx, player, &p, &ch).await?;
    }
    for (id, r) in applied {
        sqlx::query(
            "INSERT INTO reports (player_id, id, stage, won, score, lines, sent, quads, skills, seconds)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(player)
        .bind(id)
        .bind(r.stage as i32)
        .bind(r.won)
        .bind(r.score)
        .bind(r.lines as i32)
        .bind(r.sent as i32)
        .bind(r.quads as i32)
        .bind(r.skills_total() as i32)
        .bind(r.seconds as f32)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "profile": p.view(day, version), "reports": results })))
}

#[derive(Deserialize)]
struct MainBody {
    n: usize,
}

async fn claim_main(
    State(db): State<PgPool>,
    headers: HeaderMap,
    b: Result<Json<MainBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let n = body(b)?.n;
    change(&db, &headers, |p, ch| p.claim_main(ch, n)).await
}

#[derive(Deserialize)]
struct DailyBody {
    slot: usize,
}

async fn claim_daily(
    State(db): State<PgPool>,
    headers: HeaderMap,
    b: Result<Json<DailyBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let slot = body(b)?.slot;
    change(&db, &headers, |p, ch| p.claim_daily(ch, slot)).await
}

async fn claim_daily_bonus(State(db): State<PgPool>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    change(&db, &headers, |p, ch| p.claim_daily_bonus(ch)).await
}

#[derive(Deserialize)]
struct MissionBody {
    stat: String,
    tier: usize,
}

async fn claim_mission(
    State(db): State<PgPool>,
    headers: HeaderMap,
    b: Result<Json<MissionBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = body(b)?;
    change(&db, &headers, |p, ch| p.claim_mission(ch, &m.stat, m.tier)).await
}

#[derive(Deserialize)]
struct BuyBody {
    item: String,
}

async fn buy(
    State(db): State<PgPool>,
    headers: HeaderMap,
    b: Result<Json<BuyBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let item = body(b)?.item;
    change(&db, &headers, |p, ch| p.buy(ch, &item)).await
}

#[derive(Deserialize)]
struct DeckBody {
    skins: Vec<String>,
    board: String,
}

async fn set_deck(
    State(db): State<PgPool>,
    headers: HeaderMap,
    b: Result<Json<DeckBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let d = body(b)?;
    let Json(mut v) = change(&db, &headers, |p, _| p.set_deck(&d.skins, &d.board)).await?;
    v.as_object_mut().map(|o| o.remove("paid"));
    Ok(Json(v))
}

#[derive(Deserialize)]
struct ActiveBody {
    preset: usize,
}

async fn select_deck(
    State(db): State<PgPool>,
    headers: HeaderMap,
    b: Result<Json<ActiveBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let n = body(b)?.preset;
    let Json(mut v) = change(&db, &headers, |p, _| p.select_deck(n)).await?;
    v.as_object_mut().map(|o| o.remove("paid"));
    Ok(Json(v))
}

async fn import(
    State(db): State<PgPool>,
    headers: HeaderMap,
    b: Result<Json<Import>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let im = body(b)?;
    let mut clamped = Vec::new();
    let Json(mut v) = change(&db, &headers, |p, ch| {
        clamped = p.import(ch, &im, today())?;
        Ok(())
    })
    .await?;
    v["clamped"] = json!(clamped);
    Ok(Json(v))
}

/// Saves a finished online match for the player: it counts for the main quest "Play an
/// online match" (any result) and changes their trophies (content.trophies, never below 0).
/// The match was played on the server, so no report is needed; online matches pay nothing.
/// Returns the trophies, or None when the database failed (logged).
pub async fn record_online_match(db: PgPool, player: Uuid, result: Outcome) -> Option<TrophyChange> {
    let saved = async {
        let mut tx = db.begin().await?;
        sqlx::query("INSERT INTO profiles (player_id) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(player)
            .execute(&mut *tx)
            .await?;
        let old: i32 = sqlx::query_scalar("SELECT trophies FROM profiles WHERE player_id = $1 FOR UPDATE")
            .bind(player)
            .fetch_one(&mut *tx)
            .await?;
        let total = content().trophies.after(old as i64, result);
        sqlx::query(
            "UPDATE profiles SET trophies = $2,
                 stats = jsonb_set(stats, '{online_played}', to_jsonb(COALESCE((stats->>'online_played')::bigint, 0) + 1)),
                 version = version + 1, updated_at = now()
             WHERE player_id = $1",
        )
        .bind(player)
        .bind(total as i32)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(TrophyChange { change: total - old as i64, total })
    };
    match saved.await {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!("saving an online match failed: {e}");
            None
        }
    }
}
