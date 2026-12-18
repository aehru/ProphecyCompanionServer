//! Server configuration. Every field is overridable with a `PCS_`-prefixed
//! environment variable (e.g. `PCS_PORT`) or a local `.env` file — the same
//! names the Python server used, so existing deployments keep working.

use std::str::FromStr;

use anyhow::Context;

#[derive(Clone, Debug)]
pub struct Config {
    /// SQLite location. Accepts the old SQLAlchemy form
    /// (`sqlite+aiosqlite:///./data/prophecy.db`) or a plain file path.
    pub database_url: String,
    pub host: String,
    pub port: u16,
    /// Root log level: TRACE, DEBUG, INFO, WARN(ING) or ERROR.
    pub log_level: String,
    /// Join-code length in Crockford base32 chars (8 ≈ 40 bits).
    pub code_length: usize,
    /// Reject oversized WS frames before parsing.
    pub max_message_bytes: usize,
    /// Refuse NEW roster slots beyond this many per campaign (updating an
    /// existing slot always passes). Guards against a code-holder looping
    /// random charIds to fill the disk.
    pub max_projections_per_campaign: i64,
    /// Sliding-window cap on `POST /campaigns` per client IP — the endpoint is
    /// unauthenticated, so without it anyone can flood the DB.
    pub create_limit_per_hour: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            database_url: "sqlite+aiosqlite:///./data/prophecy.db".into(),
            host: "0.0.0.0".into(),
            port: 8000,
            log_level: "INFO".into(),
            code_length: 8,
            max_message_bytes: 64 * 1024,
            max_projections_per_campaign: 16,
            create_limit_per_hour: 20,
        }
    }
}

impl Config {
    /// Defaults, overridden by `.env`, overridden by the real environment.
    /// (`PCS_AUTO_CREATE` from the Python version is accepted and ignored:
    /// migrations now always run on startup.)
    pub fn from_env() -> anyhow::Result<Self> {
        // dotenvy never overwrites a variable that is already set.
        dotenvy::dotenv().ok();
        let d = Self::default();
        Ok(Self {
            database_url: var("PCS_DATABASE_URL", d.database_url)?,
            host: var("PCS_HOST", d.host)?,
            port: var("PCS_PORT", d.port)?,
            log_level: var("PCS_LOG_LEVEL", d.log_level)?,
            code_length: var("PCS_CODE_LENGTH", d.code_length)?,
            max_message_bytes: var("PCS_MAX_MESSAGE_BYTES", d.max_message_bytes)?,
            max_projections_per_campaign: var(
                "PCS_MAX_PROJECTIONS_PER_CAMPAIGN",
                d.max_projections_per_campaign,
            )?,
            create_limit_per_hour: var("PCS_CREATE_LIMIT_PER_HOUR", d.create_limit_per_hour)?,
        })
    }
}

/// Read one variable, falling back to `default` when unset.
fn var<T>(name: &str, default: T) -> anyhow::Result<T>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match std::env::var(name) {
        Ok(raw) => raw
            .trim()
            .parse()
            .with_context(|| format!("invalid value for {name}: {raw:?}")),
        Err(_) => Ok(default),
    }
}
