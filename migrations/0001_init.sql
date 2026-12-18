-- Same DDL Alembic's 0001_init produced, so an old database and a new one are
-- indistinguishable. Never edit an applied migration: add a new file instead.
CREATE TABLE campaigns (
    id INTEGER NOT NULL,
    code VARCHAR(32) NOT NULL,
    name VARCHAR(200) NOT NULL,
    gm_token_hash VARCHAR(64) NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (id)
);
CREATE UNIQUE INDEX ix_campaigns_code ON campaigns (code);
CREATE TABLE projections (
    campaign_id INTEGER NOT NULL,
    char_id VARCHAR(64) NOT NULL,
    payload TEXT NOT NULL,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (campaign_id, char_id),
    FOREIGN KEY (campaign_id) REFERENCES campaigns (id) ON DELETE CASCADE
);
