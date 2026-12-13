//! Block Coliseum game server: player accounts (login + password) over a JSON HTTP API,
//! signed-in players' game progress (progress/), and online 1 vs 1 matches over a
//! WebSocket (play/).
//! Configuration comes from the environment: DATABASE_URL (required), PORT (default 7350),
//! RUST_LOG (default "info"), and the match settings listed in play/mod.rs.
//! `block_server healthcheck` asks the running server whether it is healthy (for Docker).

mod api;
mod names;
mod play;
mod progress;
mod sim;

use std::{
    io::{IsTerminal, Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::EnvFilter;

fn port() -> u16 {
    std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(7350)
}

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        std::process::exit(if healthcheck() { 0 } else { 1 });
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_ansi(std::io::stdout().is_terminal()) // plain text in docker compose logs
        .init();
    sim::content(); // reads and checks the game's rules now, not on the first request

    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL is not set");
    let db = PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&url)
        .await
        .expect("can't connect to the database");
    sqlx::migrate!().run(&db).await.expect("database migration failed");
    tokio::spawn(api::remove_expired_sessions(db.clone()));

    let cfg = play::Config::from_env();
    tracing::info!(?cfg, "match settings");
    let lobby = play::Lobby::new(cfg);
    tokio::spawn(lobby.clone().report_stats());

    let addr = SocketAddr::from(([0, 0, 0, 0], port()));
    let listener = tokio::net::TcpListener::bind(addr).await.expect("can't open the port");
    tracing::info!("listening on {addr}");
    // On SIGTERM the server keeps answering (sign-in, progress, resumes) while matches
    // drain; only then does it stop taking requests.
    let draining = lobby.clone();
    let shutdown = async move {
        shutdown_signal().await;
        draining.drain().await;
    };
    axum::serve(listener, api::router(db, lobby).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown)
        .await
        .expect("server failed");
    tracing::info!("stopped");
}

/// Docker stops the container with SIGTERM (it waits stop_grace_period, then kills it);
/// Ctrl+C when run by hand.
async fn shutdown_signal() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.ok() };
    #[cfg(unix)]
    let term = async {
        let mut s = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("can't listen for SIGTERM");
        s.recv().await
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<Option<()>>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutting down");
}

/// The Docker image has no curl, so the binary checks itself: GET /healthcheck must answer 200.
fn healthcheck() -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port()));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(3)) else {
        return false;
    };
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let req = "GET /healthcheck HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut head = [0u8; 12];
    s.read_exact(&mut head).is_ok() && head.ends_with(b" 200")
}
