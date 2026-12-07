//! SQLite pool + migrations.
//!
//! The schema is the one the Python server (Alembic) created, so a database
//! from the old server opens as-is: see `adopt_alembic_db`.

use std::path::PathBuf;

use anyhow::{Context, bail};
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

/// The SQL files in `migrations/`, embedded into the binary at compile time —
/// the release needs no migrations folder next to it.
static MIGRATOR: Migrator = sqlx::migrate!();

/// Open (creating if needed) the database and bring its schema up to date.
pub async fn connect(database_url: &str) -> anyhow::Result<SqlitePool> {
    let path = sqlite_path(database_url)?;
    // Create the parent directory so the very first start doesn't fail with
    // "unable to open database file".
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("cannot create database directory {}", dir.display()))?;
    }
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        // WAL: reads don't block the writer. foreign_keys: the
        // projections -> campaigns ON DELETE CASCADE depends on it.
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .with_context(|| format!("cannot open database {}", path.display()))?;

    adopt_alembic_db(&pool).await?;
    MIGRATOR
        .run(&pool)
        .await
        .context("database migration failed")?;
    Ok(pool)
}

/// Turn a `PCS_DATABASE_URL` into a file path.
///
/// SQLAlchemy URLs put the path after `:///` (so `sqlite:////data/x.db` is the
/// absolute `/data/x.db`). Anything without `://` is taken as a plain path.
pub fn sqlite_path(url: &str) -> anyhow::Result<PathBuf> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Ok(PathBuf::from(url));
    };
    if !scheme.starts_with("sqlite") {
        bail!("only SQLite is supported, got a {scheme:?} database URL");
    }
    // `rest` is `/<path>`: the first slash separates host (empty) from path.
    let path = rest.strip_prefix('/').unwrap_or(rest);
    if path.is_empty() || path == ":memory:" {
        bail!("PCS_DATABASE_URL must point at a database file");
    }
    Ok(PathBuf::from(path))
}

/// A database made by the Python server has the tables but no sqlx bookkeeping
/// table, so sqlx would try to CREATE TABLE again and fail. Record the
/// migrations its schema already contains as applied, once.
///
/// The schema is read directly (does `projections.owner` exist?) rather than
/// trusting `alembic_version`, which also covers dev databases built with
/// `PCS_AUTO_CREATE` (no Alembic table at all).
async fn adopt_alembic_db(pool: &SqlitePool) -> anyhow::Result<()> {
    let table_exists = |name: &'static str| {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(name)
        .fetch_one(pool)
    };
    if table_exists("_sqlx_migrations").await? > 0 || table_exists("campaigns").await? == 0 {
        return Ok(()); // already managed by sqlx, or a brand-new database
    }

    let has_owner: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pragma_table_info('projections') WHERE name = 'owner'",
    )
    .fetch_one(pool)
    .await?;
    let applied_up_to = if has_owner > 0 { 2 } else { 1 };
    tracing::info!(applied_up_to, "adopting_python_database");

    let mut tx = pool.begin().await?;
    // Same DDL sqlx itself uses, so its later CREATE TABLE IF NOT EXISTS is a no-op.
    sqlx::query(
        "CREATE TABLE _sqlx_migrations (
            version BIGINT PRIMARY KEY,
            description TEXT NOT NULL,
            installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success BOOLEAN NOT NULL,
            checksum BLOB NOT NULL,
            execution_time BIGINT NOT NULL
        )",
    )
    .execute(&mut *tx)
    .await?;
    for m in MIGRATOR.iter().filter(|m| m.version <= applied_up_to) {
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (?, ?, TRUE, ?, 0)",
        )
        .bind(m.version)
        .bind(&*m.description) // `&*` borrows the str out of the Cow
        .bind(&*m.checksum)
        .execute(&mut *tx) // `&mut *tx`: reborrow the transaction as a connection
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::sqlite_path;
    use std::path::PathBuf;

    #[test]
    fn parses_sqlalchemy_and_plain_paths() {
        let p = |u| sqlite_path(u).unwrap();
        assert_eq!(
            p("sqlite+aiosqlite:///./data/prophecy.db"),
            PathBuf::from("./data/prophecy.db")
        );
        assert_eq!(
            p("sqlite+aiosqlite:////data/prophecy.db"),
            PathBuf::from("/data/prophecy.db")
        );
        assert_eq!(
            p("sqlite:///C:/pcs/prophecy.db"),
            PathBuf::from("C:/pcs/prophecy.db")
        );
        assert_eq!(p("prophecy.db"), PathBuf::from("prophecy.db"));
        assert!(sqlite_path("postgresql+asyncpg://u@h/db").is_err());
    }
}
