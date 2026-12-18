//! Prophecy Companion Server: a small relay between a GM's app and their
//! players' apps. REST for the campaign lifecycle, one WebSocket for live
//! sharing. The wire contract is the app repo's `docs/campaign-protocol.md`.
//!
//! Logging rule: NOTHING that grants access reaches a log line. The join code
//! is a capability (log the internal campaign id instead), a charId is only
//! ever logged truncated (`mask_char_id`), and payloads and GM tokens never.

pub mod config;
pub mod db;
mod rest;
mod ws;

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::routing::{delete, get, post};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use subtle::ConstantTimeEq;

pub use config::Config;

/// Shared by every request. Cloning is cheap: everything sits behind an `Arc`
/// (the pool is internally reference-counted too).
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    rooms: Arc<ws::Rooms>,
    create_limiter: Arc<Mutex<SlidingWindowLimiter>>,
}

/// Open the database (running migrations) and build the HTTP app.
pub async fn build_app(config: Config) -> anyhow::Result<Router> {
    let pool = db::connect(&config.database_url).await?;
    let limiter =
        SlidingWindowLimiter::new(config.create_limit_per_hour, Duration::from_secs(3600));
    let state = AppState {
        pool,
        config: Arc::new(config),
        rooms: Arc::default(),
        create_limiter: Arc::new(Mutex::new(limiter)),
    };
    Ok(Router::new()
        .route("/healthz", get(rest::healthz))
        .route("/campaigns", post(rest::create_campaign))
        .route("/campaigns/{code}", delete(rest::delete_campaign))
        .route("/ws", get(ws::ws_endpoint))
        .with_state(state))
}

/// Serve `app` on `listener` until `shutdown` resolves. Handlers read the
/// client IP (rate limiting, logs), hence the connect info.
pub async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let service = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, service)
        .with_graceful_shutdown(shutdown)
        .await
}

/// Epoch milliseconds — the app's timestamp unit.
fn now_ms() -> i64 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    since_epoch.as_millis() as i64
}

/// Enough of a charUuid to tell two slots apart in a log, too little to forge
/// one (the charId is the write capability for a roster slot).
fn mask_char_id(char_id: &str) -> String {
    let prefix: String = char_id.chars().take(6).collect();
    format!("{prefix}~")
}

// --- GM token & join code ---------------------------------------------------

/// Crockford base32 — no I, L, O, U (avoids ambiguity and accidental words).
const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

fn gen_code(length: usize) -> String {
    // `rand::random_range` uses the thread-local CSPRNG.
    (0..length)
        .map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char)
        .collect()
}

/// SHA-256 hex. A fast hash is right here: the GM token is a random 128-bit
/// value, so a slow password KDF would guard entropy it doesn't have.
fn hash_token(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// THE one way to check a presented GM token against the stored hash —
/// constant-time, and a single choke point so REST and WS can't drift apart.
fn verify_token(token: &str, token_hash: &str) -> bool {
    hash_token(token)
        .as_bytes()
        .ct_eq(token_hash.as_bytes())
        .into()
}

// --- rate limiting ------------------------------------------------------------

/// At most `limit` hits per `window`, per client IP. In-memory: fine for this
/// single-process server.
// ponytail: keys are never pruned, so memory grows with distinct IPs; add a
// periodic sweep if a public instance ever sees that matter.
struct SlidingWindowLimiter {
    limit: usize,
    window: Duration,
    hits: HashMap<IpAddr, VecDeque<Instant>>,
}

impl SlidingWindowLimiter {
    fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            hits: HashMap::new(),
        }
    }

    fn allow(&mut self, key: IpAddr) -> bool {
        let now = Instant::now();
        let hits = self.hits.entry(key).or_default();
        // Drop expired hits from the front (they are pushed in time order).
        while hits
            .front()
            .is_some_and(|&t| now.duration_since(t) > self.window)
        {
            hits.pop_front();
        }
        if hits.len() >= self.limit {
            return false;
        }
        hits.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_hash_round_trip() {
        let h = hash_token("secret");
        assert_eq!(h.len(), 64);
        assert!(verify_token("secret", &h));
        assert!(!verify_token("other", &h));
    }

    #[test]
    fn codes_use_the_alphabet() {
        let code = gen_code(8);
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|b| ALPHABET.contains(&b)));
    }

    #[test]
    fn limiter_caps_per_key() {
        let mut l = SlidingWindowLimiter::new(2, Duration::from_secs(60));
        let (a, b) = ("1.1.1.1".parse().unwrap(), "2.2.2.2".parse().unwrap());
        assert!(l.allow(a) && l.allow(a));
        assert!(!l.allow(a));
        assert!(l.allow(b));
    }
}
