//! A database created by the Python server (Alembic) must open and upgrade.

mod common;

use sqlx::sqlite::SqliteConnectOptions;

/// Alembic 0001 schema, with its bookkeeping table and one row of data — a
/// GM who never upgraded past the first Python release.
const ALEMBIC_0001: &str = "
CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL PRIMARY KEY);
INSERT INTO alembic_version VALUES ('0001');
CREATE TABLE campaigns (id INTEGER NOT NULL, code VARCHAR(32) NOT NULL, name VARCHAR(200) NOT NULL,
    gm_token_hash VARCHAR(64) NOT NULL, created_at BIGINT NOT NULL, PRIMARY KEY (id));
CREATE UNIQUE INDEX ix_campaigns_code ON campaigns (code);
CREATE TABLE projections (campaign_id INTEGER NOT NULL, char_id VARCHAR(64) NOT NULL,
    payload TEXT NOT NULL, updated_at BIGINT NOT NULL, PRIMARY KEY (campaign_id, char_id),
    FOREIGN KEY(campaign_id) REFERENCES campaigns (id) ON DELETE CASCADE);
-- hash of 'gm-secret-token'
INSERT INTO campaigns VALUES (1, 'OLDCODE1', 'Vieille table',
    '0a1f0b1e8a7ad0d9e0a4e0df4ac87bd0bd9f8ab8c97e36ea2c2e5ad9c3fd2c17', 0);
INSERT INTO projections VALUES (1, 'char-1', '{\"nom\":\"Kael\"}', 5);
";

#[tokio::test]
async fn opens_and_upgrades_a_python_era_database() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("old.db");
    {
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        sqlx::raw_sql(ALEMBIC_0001).execute(&pool).await.unwrap();
        pool.close().await;
    }

    let s = common::start_on(dir, db_path).await;
    let pool = s.db().await;
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(applied, vec![1, 2]);
    // 0002 ran on top: the old row got the column default.
    let owner: String =
        sqlx::query_scalar("SELECT owner FROM projections WHERE char_id = 'char-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(owner, "player");

    // And the server serves it: the old campaign is still there.
    assert_eq!(s.delete_campaign("OLDCODE1", "wrong").await.status(), 403);
}
