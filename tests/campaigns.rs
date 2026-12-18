//! REST: health, campaign create/delete, rate limit.

mod common;

use serde_json::json;

#[tokio::test]
async fn healthz() {
    let s = common::start().await;
    let r = s
        .http
        .get(format!("{}/healthz", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap(),
        json!({ "ok": true })
    );
}

#[tokio::test]
async fn create_returns_code_and_id() {
    let s = common::start().await;
    let body = s.create_campaign("La Nuit des Dragons", "t").await;
    assert!(body["campaignId"].is_i64());
    assert_eq!(body["code"].as_str().unwrap().len(), 8);
}

#[tokio::test]
async fn codes_are_distinct() {
    let s = common::start().await;
    assert_ne!(s.code().await, s.code().await);
}

#[tokio::test]
async fn delete_with_right_token() {
    let s = common::start().await;
    let code = s.create_campaign("Table", "right").await["code"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(s.delete_campaign(&code, "right").await.status(), 204);
}

#[tokio::test]
async fn delete_wrong_token_forbidden() {
    let s = common::start().await;
    let code = s.create_campaign("Table", "right").await["code"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(s.delete_campaign(&code, "wrong").await.status(), 403);
}

#[tokio::test]
async fn delete_unknown_code_not_found() {
    let s = common::start().await;
    assert_eq!(
        s.delete_campaign("ZZZZZZZZ", "whatever").await.status(),
        404
    );
}

#[tokio::test]
async fn delete_removes_the_projections_too() {
    let s = common::start().await;
    let code = s.code().await;
    let mut player = s.player(&code).await;
    player
        .send(common::share("char-1", json!({ "nom": "Kael" })))
        .await;
    player.ping().await;
    player.close().await;

    assert_eq!(s.delete_campaign(&code, common::TOKEN).await.status(), 204);
    let pool = s.db().await;
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM projections")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn create_is_rate_limited_per_ip() {
    let s = common::start().await; // limit is 5 per hour in tests
    for _ in 0..5 {
        s.code().await;
    }
    assert_eq!(s.post_campaign("Flood", "t").await.status(), 429);
}
