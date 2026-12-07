//! WebSocket protocol v2 — the behavioural spec, ported from `test_ws.py`.

mod common;

use std::time::Duration;

use common::{TOKEN, hello_gm, offline, share, unshare};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn gm_hello_gets_welcome_then_empty_roster() {
    let s = common::start().await;
    let code = s.create_campaign("Table A", TOKEN).await["code"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut gm = s.ws().await;
    gm.send(hello_gm(&code, TOKEN)).await;
    let welcome = gm.recv().await;
    assert_eq!(welcome["type"], "welcome");
    assert_eq!(
        welcome["campaign"],
        json!({ "code": code, "name": "Table A" })
    );
    assert_eq!(welcome["role"], "gm");
    assert_eq!(
        gm.recv().await,
        json!({ "v": 2, "type": "roster", "characters": [] })
    );
}

/// Each rejected hello gets one error frame, then the server closes.
async fn assert_rejected(s: &common::TestServer, hello: Value, error_code: &str) {
    let mut ws = s.ws().await;
    ws.send(hello).await;
    let err = ws.recv().await;
    assert_eq!(err["type"], "error");
    assert_eq!(err["code"], error_code);
    assert!(ws.next().await.is_none(), "socket should be closed");
}

#[tokio::test]
async fn gm_bad_token_rejected() {
    let s = common::start().await;
    let code = s.code().await;
    assert_rejected(&s, hello_gm(&code, "nope"), "forbidden").await;
    // A GM hello with no token at all is just as forbidden.
    assert_rejected(
        &s,
        json!({ "v": 2, "type": "hello", "role": "gm", "code": code }),
        "forbidden",
    )
    .await;
}

#[tokio::test]
async fn unknown_campaign_rejected() {
    let s = common::start().await;
    assert_rejected(&s, hello_gm("ZZZZZZZZ", TOKEN), "no_campaign").await;
}

#[tokio::test]
async fn malformed_hello_rejected() {
    let s = common::start().await;
    let code = s.code().await;
    assert_rejected(
        &s,
        json!({ "v": 2, "type": "hello", "role": "admin", "code": code }),
        "bad_hello",
    )
    .await;
    assert_rejected(&s, json!({ "v": 2, "type": "ping" }), "bad_hello").await;
    let mut ws = s.ws().await;
    ws.send_raw(Message::text("not json")).await;
    assert_eq!(ws.recv().await["code"], "bad_json");
}

/// The v2 break is loud: a stale app gets a dedicated error code.
#[tokio::test]
async fn v1_hello_rejected_unsupported_version() {
    let s = common::start().await;
    let code = s.code().await;
    let v1 =
        json!({ "v": 1, "type": "hello", "role": "player", "code": code, "charId": "char-uuid-1" });
    let missing_v = json!({ "type": "hello", "role": "gm", "code": code, "gmToken": TOKEN });
    assert_rejected(&s, v1, "unsupported_version").await;
    assert_rejected(&s, missing_v, "unsupported_version").await;
}

/// A player hello is silent; the first `share` doubles as presence.
#[tokio::test]
async fn share_marks_online_and_disconnect_reports_offline() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;
    let mut player = s.player(&code).await;

    gm.ping().await; // nothing was queued for the GM by the hello itself

    player
        .send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    let update = gm.recv().await;
    assert_eq!(update["type"], "update");
    assert_eq!(update["charId"], "char-uuid-1");

    player.close().await;
    assert_eq!(gm.recv().await, offline("char-uuid-1"));
}

/// A second socket re-sharing the same charId takes over the slot: when the
/// FIRST closes afterwards, the GM must not hear the character went offline.
#[tokio::test]
async fn reconnect_does_not_report_the_slot_offline() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;

    let mut old = s.player(&code).await;
    old.send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    assert_eq!(gm.recv().await["type"], "update");

    let mut new = s.player(&code).await;
    new.send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    assert_eq!(gm.recv().await["type"], "update");

    old.close().await; // returns once the server has cleaned up
    new.ping().await;
    gm.ping().await; // nothing was queued before the pong

    new.close().await;
    assert_eq!(gm.recv().await, offline("char-uuid-1"));
}

#[tokio::test]
async fn roster_reflects_a_stored_projection() {
    let s = common::start().await;
    let body = s.create_campaign("Table", TOKEN).await;
    let code = body["code"].as_str().unwrap();
    // Seed the row directly: owner falls back to its column default.
    sqlx::query(
        "INSERT INTO projections (campaign_id, char_id, payload, updated_at) VALUES (?, ?, ?, ?)",
    )
    .bind(body["campaignId"].as_i64().unwrap())
    .bind("char-uuid-1")
    .bind(r#"{"nom":"Kael"}"#)
    .bind(1_753_000_000_000_i64)
    .execute(&s.db().await)
    .await
    .unwrap();

    let roster = s.roster(code).await;
    assert_eq!(
        roster,
        vec![json!({
            "charId": "char-uuid-1",
            "character": { "nom": "Kael" },
            "online": false,
            "updatedAt": 1_753_000_000_000_i64,
            "owner": "player",
        })]
    );
}

#[tokio::test]
async fn ping_pong() {
    let s = common::start().await;
    let (mut gm, _) = s.gm(&s.code().await).await;
    gm.ping().await;
}

#[tokio::test]
async fn share_streams_update_to_gm_and_persists() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;
    let mut player = s.player(&code).await;

    // Key order and non-ASCII survive the round trip.
    let character = json!({ "nom": "Kaël", "conditions": "", "a": 1 });
    player.send(share("char-uuid-1", character.clone())).await;
    let update = gm.recv().await;
    assert_eq!(update["type"], "update");
    assert_eq!(update["charId"], "char-uuid-1");
    assert_eq!(update["character"], character);
    assert_eq!(update["owner"], "player");
    assert!(update["updatedAt"].is_i64());

    player.close().await;
    assert_eq!(gm.recv().await, offline("char-uuid-1"));

    // Disconnect does NOT purge — only unshare does.
    let roster = s.roster(&code).await;
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0]["character"].to_string(), character.to_string());
}

#[tokio::test]
async fn share_is_latest_only_upsert() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;
    let mut player = s.player(&code).await;

    player
        .send(share("char-uuid-1", json!({ "nom": "Kael", "pv": 10 })))
        .await;
    gm.recv().await;
    player
        .send(share("char-uuid-1", json!({ "nom": "Kael", "pv": 7 })))
        .await;
    assert_eq!(
        gm.recv().await["character"],
        json!({ "nom": "Kael", "pv": 7 })
    );

    let roster = s.roster(&code).await;
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0]["character"], json!({ "nom": "Kael", "pv": 7 }));
}

/// One socket may hold N slots; ALL flip offline when it goes away.
#[tokio::test]
async fn player_shares_two_chars_one_socket() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;
    let mut player = s.player(&code).await;

    player.send(share("char-A", json!({ "nom": "Kael" }))).await;
    assert_eq!(gm.recv().await["charId"], "char-A");
    player
        .send(share("char-B", json!({ "nom": "Garde PNJ" })))
        .await;
    assert_eq!(gm.recv().await["charId"], "char-B");

    player.close().await;
    assert_eq!(gm.recv().await, offline("char-A"));
    assert_eq!(gm.recv().await, offline("char-B"));

    let ids: Vec<Value> = s
        .roster(&code)
        .await
        .iter()
        .map(|e| e["charId"].clone())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&json!("char-A")) && ids.contains(&json!("char-B")));
}

/// The GM shares NPCs over the same socket, stamped owner=gm.
#[tokio::test]
async fn gm_shares_pnj() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;
    gm.send(share("pnj-uuid-1", json!({ "nom": "Bandit" })))
        .await;
    let update = gm.recv().await; // echoed to every GM socket, including self
    assert_eq!(update["type"], "update");
    assert_eq!(update["charId"], "pnj-uuid-1");
    assert_eq!(update["owner"], "gm");
    gm.close().await;

    let roster = s.roster(&code).await;
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0]["owner"], "gm");
}

/// unshare is the GM's kick: purge only, the next share re-adds the entry.
#[tokio::test]
async fn gm_kick_removes_any_entry_and_reshare_readds() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;
    let mut player = s.player(&code).await;

    player
        .send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    gm.recv().await;

    gm.send(unshare("char-uuid-1")).await;
    assert_eq!(
        gm.recv().await,
        json!({ "v": 2, "type": "remove", "charId": "char-uuid-1" })
    );

    player
        .send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    let readd = gm.recv().await;
    assert_eq!(readd["type"], "update");
    assert_eq!(readd["owner"], "player");

    player.close().await;
    assert_eq!(gm.recv().await, offline("char-uuid-1"));
}

#[tokio::test]
async fn owner_flips_on_reshare_by_other_role() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;
    let mut player = s.player(&code).await;

    player
        .send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    assert_eq!(gm.recv().await["owner"], "player");
    gm.send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    assert_eq!(gm.recv().await["owner"], "gm");

    // No offline on the player's exit: the GM's share claimed the charId too.
    player.close().await;
    gm.ping().await;
    gm.close().await;

    assert_eq!(s.roster(&code).await[0]["owner"], "gm");
}

#[tokio::test]
async fn unshare_purges_and_notifies_gm() {
    let s = common::start().await;
    let code = s.code().await;
    let (mut gm, _) = s.gm(&code).await;
    let mut player = s.player(&code).await;

    player
        .send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    gm.recv().await;
    player.send(unshare("char-uuid-1")).await;
    assert_eq!(
        gm.recv().await,
        json!({ "v": 2, "type": "remove", "charId": "char-uuid-1" })
    );

    // Idempotent: a second unshare is silent and leaves the socket usable.
    player.send(unshare("char-uuid-1")).await;
    player.ping().await;
    player.close().await;
    gm.ping().await; // no presence either: the player no longer held it
    assert!(s.roster(&code).await.is_empty());
}

#[tokio::test]
async fn oversized_frame_rejected() {
    let s = common::start().await;
    let mut player = s.player(&s.code().await).await;
    let big = "x".repeat(64 * 1024 + 1);
    player
        .send(share("char-uuid-1", json!({ "nom": big })))
        .await;
    let err = player.recv().await;
    assert_eq!(err["type"], "error");
    assert_eq!(err["code"], "too_big");
    player.ping().await; // the socket survives
}

#[tokio::test]
async fn projection_cap_blocks_new_slots_not_updates() {
    let s = common::start().await; // cap is 3 in tests
    let code = s.code().await;
    let mut player = s.player(&code).await;
    for i in 0..3 {
        player
            .send(share(
                &format!("char-{i}"),
                json!({ "nom": format!("P{i}") }),
            ))
            .await;
    }
    player.ping().await; // frames are handled in order: the shares are done

    player
        .send(share("char-overflow", json!({ "nom": "Trop" })))
        .await;
    let err = player.recv().await;
    assert_eq!(err["type"], "error");
    assert_eq!(err["code"], "campaign_full");

    // Updating an existing slot at capacity still passes.
    player
        .send(share("char-0", json!({ "nom": "P0", "pv": 5 })))
        .await;
    player.ping().await; // no error frame came first
    player.close().await;

    let roster = s.roster(&code).await;
    assert_eq!(roster.len(), 3);
    let p0 = roster.iter().find(|e| e["charId"] == "char-0").unwrap();
    assert_eq!(p0["character"], json!({ "nom": "P0", "pv": 5 }));
}

#[tokio::test]
async fn invalid_share_payload_rejected() {
    let s = common::start().await;
    let mut player = s.player(&s.code().await).await;
    // `character` must be a JSON object.
    let bad = json!({ "v": 2, "type": "share", "charId": "char-uuid-1", "character": 42 });
    player.send(bad).await;
    assert_eq!(player.recv().await["code"], "bad_share");
    player.send(json!({ "v": 2, "type": "unshare" })).await;
    assert_eq!(player.recv().await["code"], "bad_unshare");
}

#[tokio::test]
async fn unknown_type_and_bad_json_keep_the_socket() {
    let s = common::start().await;
    let mut player = s.player(&s.code().await).await;
    player.send(json!({ "v": 2, "type": "dance" })).await;
    let err = player.recv().await;
    assert_eq!(err["code"], "unknown_type");
    assert_eq!(err["message"], "Unknown message type: 'dance'.");
    player.send_raw(Message::text("[1, 2]")).await;
    assert_eq!(player.recv().await["code"], "bad_json");
    player.ping().await;
}

/// TODO.md fix: the GM deletes the campaign while a player is connected; the
/// player's next share gets `no_campaign` and a close, not a crash.
#[tokio::test]
async fn share_on_deleted_campaign_sends_no_campaign_and_closes() {
    let s = common::start().await;
    let code = s.code().await;
    let mut player = s.player(&code).await;
    assert_eq!(s.delete_campaign(&code, TOKEN).await.status(), 204);

    player
        .send(share("char-uuid-1", json!({ "nom": "Kael" })))
        .await;
    assert_eq!(player.recv().await["code"], "no_campaign");
    let closed = tokio::time::timeout(Duration::from_secs(5), player.next())
        .await
        .unwrap();
    assert!(closed.is_none(), "socket should be closed");
    // The server itself is fine.
    s.code().await;
}
