//! Counters for the `stats` line the server logs every minute: what's open now
//! (connections, queue, rooms) and what happened in the last minute (matches, resumes,
//! refusals, shadow disagreements, closed connections). Never logins.

use std::sync::{
    atomic::{AtomicI64, AtomicU64, Ordering::Relaxed},
    Arc,
};
use std::time::Duration;

use super::protocol::EndReason;

#[derive(Default)]
pub struct Stats {
    // Open now.
    pub connections: AtomicI64,
    /// Seats waiting for their bot (the PvP waiting seat is counted by the Lobby).
    pub waiting_for_bot: AtomicI64,
    bot_rooms: AtomicI64,
    pvp_rooms: AtomicI64,
    // Since the last line.
    started: AtomicU64,
    by_score: AtomicU64,
    by_timeout: AtomicU64,
    by_disconnect: AtomicU64,
    /// Matches stopped by a restart (the drain ran out of time).
    stopped: AtomicU64,
    pub resumed: AtomicU64,
    pub resume_failed: AtomicU64,
    waits: AtomicU64,
    waited_ms: AtomicU64,
    /// Players' messages the referees refused or held back.
    refused: AtomicU64,
    /// Protocol 4 players whose shadow board agreed with them all match, or didn't.
    shadow_ok: AtomicU64,
    shadow_off: AtomicU64,
    pub silent: AtomicU64,
    pub flood: AtomicU64,
    pub replaced: AtomicU64,
}

/// A room that is playing: counted in `bot_rooms` or `pvp_rooms` until it's dropped.
pub struct Playing(Arc<Stats>, bool);

impl Playing {
    pub fn new(stats: Arc<Stats>, bot: bool) -> Playing {
        stats.started.fetch_add(1, Relaxed);
        stats.rooms(bot).fetch_add(1, Relaxed);
        Playing(stats, bot)
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.0.rooms(self.1).fetch_sub(1, Relaxed);
    }
}

impl Stats {
    fn rooms(&self, bot: bool) -> &AtomicI64 {
        if bot {
            &self.bot_rooms
        } else {
            &self.pvp_rooms
        }
    }

    /// Rooms still playing (not the finished ones that wait for a late resume).
    pub fn playing(&self) -> i64 {
        self.bot_rooms.load(Relaxed) + self.pvp_rooms.load(Relaxed)
    }

    pub fn waited(&self, d: Duration) {
        self.waits.fetch_add(1, Relaxed);
        self.waited_ms.fetch_add(d.as_millis() as u64, Relaxed);
    }

    /// A finished match: how it ended, its referees' refusals, its shadow summaries ("-"
    /// for the bot and protocol 2/3).
    pub fn ended(&self, reason: Option<EndReason>, refused: u32, shadows: &[String]) {
        let n = match reason {
            Some(EndReason::Score) => &self.by_score,
            Some(EndReason::Timeout) => &self.by_timeout,
            Some(EndReason::Disconnect) => &self.by_disconnect,
            None => &self.stopped,
        };
        n.fetch_add(1, Relaxed);
        self.refused.fetch_add(refused as u64, Relaxed);
        for s in shadows.iter().filter(|s| *s != "-") {
            if s == "ok" { &self.shadow_ok } else { &self.shadow_off }.fetch_add(1, Relaxed);
        }
    }

    /// Reads what's open now and takes the last minute's counts (they start again at 0).
    pub fn take(&self, pvp_waiting: bool) -> Snapshot {
        let take = |a: &AtomicU64| a.swap(0, Relaxed);
        let waits = take(&self.waits);
        let waited_ms = take(&self.waited_ms);
        Snapshot {
            connections: self.connections.load(Relaxed),
            queued: self.waiting_for_bot.load(Relaxed) + pvp_waiting as i64,
            bot_rooms: self.bot_rooms.load(Relaxed),
            pvp_rooms: self.pvp_rooms.load(Relaxed),
            started: take(&self.started),
            ended: [take(&self.by_score), take(&self.by_timeout), take(&self.by_disconnect), take(&self.stopped)],
            resumes: [take(&self.resumed), take(&self.resume_failed)],
            wait_s: if waits == 0 { 0.0 } else { (waited_ms / waits) as f64 / 1000.0 },
            refused: take(&self.refused),
            shadow: [take(&self.shadow_ok), take(&self.shadow_off)],
            closed: [take(&self.silent), take(&self.flood), take(&self.replaced)],
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Snapshot {
    pub connections: i64,
    pub queued: i64,
    pub bot_rooms: i64,
    pub pvp_rooms: i64,
    pub started: u64,
    /// By score, timeout, disconnect, stopped by a restart.
    pub ended: [u64; 4],
    /// Came back, couldn't.
    pub resumes: [u64; 2],
    /// Average seconds in the queue, of the players whose match started.
    pub wait_s: f64,
    pub refused: u64,
    /// Agreed, disagreed.
    pub shadow: [u64; 2],
    /// Went silent, flooded, replaced by a newer connection.
    pub closed: [u64; 3],
}

impl Snapshot {
    /// Nothing open and nothing happened: no line.
    pub fn idle(&self) -> bool {
        *self == Snapshot { wait_s: self.wait_s, ..Snapshot::zero() }
    }

    fn zero() -> Snapshot {
        Snapshot {
            connections: 0,
            queued: 0,
            bot_rooms: 0,
            pvp_rooms: 0,
            started: 0,
            ended: [0; 4],
            resumes: [0; 2],
            wait_s: 0.0,
            refused: 0,
            shadow: [0; 2],
            closed: [0; 3],
        }
    }

    pub fn log(&self) {
        let s = self;
        tracing::info!(
            connections = s.connections,
            queued = s.queued,
            bot_rooms = s.bot_rooms,
            pvp_rooms = s.pvp_rooms,
            started = s.started,
            ended = ?s.ended,
            resumes = ?s.resumes,
            wait_s = s.wait_s,
            refused = s.refused,
            shadow = ?s.shadow,
            closed = ?s.closed,
            "stats (ended: score, timeout, disconnect, restart; resumes: ok, failed; shadow: ok, off; closed: silent, flood, replaced)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_starts_again() {
        let stats = Arc::new(Stats::default());
        assert!(stats.take(false).idle());
        let bot = Playing::new(stats.clone(), true);
        let pvp = Playing::new(stats.clone(), false);
        assert_eq!(stats.playing(), 2);
        drop(bot);
        stats.ended(Some(EndReason::Score), 3, &["ok".into(), "-".into()]);
        stats.ended(None, 0, &["2 off".into(), "lost (piece), 1 off".into()]);
        stats.waited(Duration::from_millis(1500));
        stats.waited(Duration::from_millis(500));
        stats.silent.fetch_add(1, Relaxed);
        let s = stats.take(true);
        assert_eq!((s.queued, s.bot_rooms, s.pvp_rooms, s.started), (1, 0, 1, 2));
        assert_eq!(s.ended, [1, 0, 0, 1]);
        assert_eq!((s.wait_s, s.refused, s.shadow, s.closed), (1.0, 3, [1, 2], [1, 0, 0]));
        let s = stats.take(false);
        assert_eq!((s.started, s.ended, s.refused, s.pvp_rooms), (0, [0; 4], 0, 1), "counts start again, open rooms stay");
        assert!(!s.idle());
        drop(pvp);
        assert!(stats.take(false).idle());
    }
}
