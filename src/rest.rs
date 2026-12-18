//! REST endpoints: campaign create/delete and the health probe.

use std::net::SocketAddr;

use axum::Json;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{AppState, gen_code, hash_token, now_ms, verify_token};

pub async fn healthz() -> Json<serde_json::Value> {
    Json(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCampaignIn {
    name: String,
    #[serde(alias = "gm_token")]
    gm_token: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCampaignOut {
    campaign_id: i64,
    code: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteCampaignIn {
    #[serde(alias = "gm_token")]
    gm_token: String,
}

/// An error answered as `{"detail": "..."}`, the shape FastAPI used.
pub struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "detail": self.1 }))).into_response()
    }
}

/// Lets `?` turn a database error into a logged 500.
impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        tracing::error!(error = %err, "unhandled_error");
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.")
    }
}

pub async fn create_campaign(
    State(state): State<AppState>,
    // The socket peer — behind a reverse proxy that's the proxy (TODO.md).
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<CreateCampaignIn>,
) -> Result<(StatusCode, Json<CreateCampaignOut>), ApiError> {
    let ip = peer.ip();
    // The lock is held for this one call only, never across an `.await`.
    if !state.create_limiter.lock().unwrap().allow(ip) {
        tracing::warn!(%ip, limit = state.config.create_limit_per_hour, "create_rate_limited");
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many campaigns created; retry later.",
        ));
    }

    // Retry on the (unlikely) code collision: the UNIQUE index is the check.
    for _ in 0..10 {
        let code = gen_code(state.config.code_length);
        let inserted: Option<i64> = sqlx::query_scalar(
            "INSERT INTO campaigns (code, name, gm_token_hash, created_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (code) DO NOTHING
             RETURNING id",
        )
        .bind(&code)
        .bind(&body.name)
        .bind(hash_token(&body.gm_token))
        .bind(now_ms())
        .fetch_optional(&state.pool)
        .await?;
        if let Some(campaign_id) = inserted {
            // `code` is the join capability — only the internal id is logged.
            tracing::info!(campaign_id, %ip, "campaign_created");
            return Ok((
                StatusCode::CREATED,
                Json(CreateCampaignOut { campaign_id, code }),
            ));
        }
    }
    tracing::error!("could not allocate a unique campaign code");
    Err(ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error.",
    ))
}

pub async fn delete_campaign(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(code): Path<String>,
    Json(body): Json<DeleteCampaignIn>,
) -> Result<StatusCode, ApiError> {
    let ip = peer.ip();
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT id, gm_token_hash FROM campaigns WHERE code = ?")
            .bind(&code)
            .fetch_optional(&state.pool)
            .await?;
    let Some((campaign_id, token_hash)) = row else {
        tracing::warn!(%ip, "delete_unknown_campaign");
        return Err(ApiError(StatusCode::NOT_FOUND, "Unknown campaign code."));
    };
    if !verify_token(&body.gm_token, &token_hash) {
        tracing::warn!(campaign_id, %ip, via = "http_delete", "bad_gm_token");
        return Err(ApiError(StatusCode::FORBIDDEN, "Bad GM token."));
    }
    // The FK cascade removes the campaign's projections.
    sqlx::query("DELETE FROM campaigns WHERE id = ?")
        .bind(campaign_id)
        .execute(&state.pool)
        .await?;
    tracing::info!(campaign_id, %ip, "campaign_deleted");
    Ok(StatusCode::NO_CONTENT)
}
