//! WebSocket endpoint + in-memory rooms (protocol v2).
//!
//! `hello` (identifies the session, not a character) -> `welcome`; a GM then
//! gets the persisted `roster` and a live `update`/`remove`/`presence` stream.
//! Any member pushes projections with `share` (latest-only UPSERT, one socket
//! may hold N characters) and withdraws them with `unshare`. A GM sharing is a
//! GM-run PNJ (`owner = "gm"`); a GM unsharing someone else's entry is a kick
//! (purge only — the player's next share re-adds it). `ping`/`pong` keeps the
//! socket warm.
//!
//! Rooms and presence live in memory and die with the process; the durable
//! truth is the `projections` table, so a GM reconnect replays the roster.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::response::Response;
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::{AppState, mask_char_id, now_ms, verify_token};

// --- rooms --------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    Gm,
    Player,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::Gm => "gm",
            Role::Player => "player",
        }
    }
}

/// One live socket, as the room sees it.
struct Member {
    role: Role,
    campaign_id: i64,
    /// Queue to this socket's writer task. Sending never blocks; it fails only
    /// once the writer is gone (the socket died).
    tx: UnboundedSender<Message>,
    /// The characters this socket currently shares. Presence is the union
    /// across all members of the room.
    char_ids: HashSet<String>,
}

/// Live members per campaign code.
///
/// A plain `std::sync::Mutex` is enough: it is only ever held for a few map
/// operations and channel sends, never across an `.await`.
#[derive(Default)]
pub struct Rooms {
    rooms: Mutex<HashMap<String, HashMap<u64, Member>>>,
    next_id: AtomicU64,
}

impl Rooms {
    fn add(&self, code: &str, member: Member) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut rooms = self.rooms.lock().unwrap();
        rooms.entry(code.to_owned()).or_default().insert(id, member);
        id
    }

    fn remove(&self, code: &str, id: u64) -> Option<Member> {
        let mut rooms = self.rooms.lock().unwrap();
        let room = rooms.get_mut(code)?;
        let member = room.remove(&id);
        if room.is_empty() {
            rooms.remove(code);
        }
        member
    }

    /// Record that socket `id` now holds `char_id` (`held = true`) or no
    /// longer does (`held = false`).
    fn set_held(&self, code: &str, id: u64, char_id: &str, held: bool) {
        let mut rooms = self.rooms.lock().unwrap();
        if let Some(member) = rooms.get_mut(code).and_then(|room| room.get_mut(&id)) {
            if held {
                member.char_ids.insert(char_id.to_owned());
            } else {
                member.char_ids.remove(char_id);
            }
        }
    }

    fn online_char_ids(&self, code: &str) -> HashSet<String> {
        let rooms = self.rooms.lock().unwrap();
        rooms
            .get(code)
            .into_iter()
            .flat_map(|room| room.values())
            .flat_map(|member| member.char_ids.iter().cloned())
            .collect()
    }

    /// Send to every live GM of the room. A failed send means a dead socket:
    /// evict it, so one vanished GM can't break the sender's handler.
    fn notify_gms(&self, code: &str, message: &Value) {
        let text = message.to_string();
        let mut rooms = self.rooms.lock().unwrap();
        let Some(room) = rooms.get_mut(code) else {
            return;
        };
        room.retain(|_, m| {
            if m.role != Role::Gm || m.tx.send(Message::Text(text.as_str().into())).is_ok() {
                return true;
            }
            tracing::warn!(campaign_id = m.campaign_id, "gm_send_failed");
            false
        });
        if room.is_empty() {
            rooms.remove(code);
        }
    }
}

// --- messages -------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hello {
    /// Missing `v` means a v1 client, which gets `unsupported_version`.
    #[serde(default = "v1")]
    v: i64,
    #[serde(rename = "type")]
    _kind: HelloType,
    role: Role,
    code: String,
    #[serde(default, alias = "gm_token")]
    gm_token: Option<String>,
}

fn v1() -> i64 {
    1
}

/// Only `"type": "hello"` deserializes.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum HelloType {
    Hello,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Share {
    #[serde(alias = "char_id")]
    char_id: String,
    /// Stored as opaque JSON (tolerant reader) — only "is an object" is checked.
    character: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Unshare {
    #[serde(alias = "char_id")]
    char_id: String,
}

fn error_frame(code: &str, message: &str) -> Value {
    json!({ "v": 2, "type": "error", "code": code, "message": message })
}

// --- connection -------------------------------------------------------------------

pub async fn ws_endpoint(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    // Transport-level ceiling, well above the protocol cap: frames between the
    // two get a polite `too_big` error, absurd ones just drop the connection.
    let transport_cap = state
        .config
        .max_message_bytes
        .saturating_mul(2)
        .max(1 << 20);
    ws.max_message_size(transport_cap)
        .on_upgrade(move |socket| handle_socket(socket, state, peer.ip()))
}

/// What one read from the socket produced.
enum Incoming {
    Frame(Value),
    /// Unusable frame: (error code, message).
    Bad(&'static str, String),
    Closed,
}

/// Read one frame, enforcing the size cap BEFORE parsing.
async fn receive(stream: &mut SplitStream<WebSocket>, max_bytes: usize) -> Incoming {
    loop {
        let text = match stream.next().await {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(Message::Binary(_))) => {
                return Incoming::Bad("bad_json", "Frame is not valid JSON.".into());
            }
            // Ping/pong control frames are answered by axum itself.
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Incoming::Closed,
        };
        if text.len() > max_bytes {
            return Incoming::Bad("too_big", format!("Frame exceeds {max_bytes} bytes."));
        }
        return match serde_json::from_str::<Value>(&text) {
            Ok(value @ Value::Object(_)) => Incoming::Frame(value),
            Ok(_) => Incoming::Bad("bad_json", "Frame must be a JSON object.".into()),
            Err(_) => Incoming::Bad("bad_json", "Frame is not valid JSON.".into()),
        };
    }
}

/// Everything a handler needs about its own socket.
struct Session {
    state: AppState,
    tx: UnboundedSender<Message>,
    code: String,
    member_id: u64,
    campaign_id: i64,
    role: Role,
}

impl Session {
    fn send(&self, message: Value) {
        // Fails only if the writer is gone; the read loop notices the close.
        let _ = self.tx.send(Message::Text(message.to_string().into()));
    }

    fn error(&self, code: &str, message: &str) {
        self.send(error_frame(code, message));
    }
}

/// Handler outcome: keep reading, or close the socket.
enum Flow {
    Continue,
    Close,
}

async fn handle_socket(socket: WebSocket, state: AppState, ip: IpAddr) {
    let (mut sink, mut stream) = socket.split();
    // All outgoing frames go through this channel to ONE writer task, so this
    // handler's replies and other sockets' broadcasts never write concurrently.
    let (tx, mut rx) = unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            let is_close = matches!(message, Message::Close(_));
            if sink.send(message).await.is_err() || is_close {
                break;
            }
        }
    });

    // Rejecting queues an error frame, then a close frame, on the writer.
    let reject = |code: &str, message: &str| {
        let _ = tx.send(Message::Text(error_frame(code, message).to_string().into()));
        let _ = tx.send(Message::Close(None));
    };

    if let Some(session) = open_session(&state, &tx, &mut stream, ip, reject).await {
        run_session(&session, &mut stream).await;
    }

    // Dropping our sender ends the writer once its queue drains.
    drop(tx);
    let _ = writer.await;
}

/// Hello phase: validate, authenticate, join the room, send welcome (+ roster
/// for a GM). `None` means the socket was rejected and should close.
async fn open_session(
    state: &AppState,
    tx: &UnboundedSender<Message>,
    stream: &mut SplitStream<WebSocket>,
    ip: IpAddr,
    reject: impl Fn(&str, &str),
) -> Option<Session> {
    let raw = match receive(stream, state.config.max_message_bytes).await {
        Incoming::Frame(raw) => raw,
        Incoming::Bad(code, message) => {
            tracing::warn!(stage = "hello", reason = code, %ip, "bad_frame");
            reject(code, &message);
            return None;
        }
        Incoming::Closed => return None,
    };
    let Ok(hello) = serde_json::from_value::<Hello>(raw) else {
        tracing::warn!(stage = "hello", reason = "bad_hello", %ip, "bad_frame");
        reject("bad_hello", "First frame must be a valid hello.");
        return None;
    };
    // Hard v2 gate: v1 clients get a clear error, not subtly broken semantics.
    if hello.v != 2 {
        tracing::warn!(stage = "hello", reason = "unsupported_version", %ip, "bad_frame");
        reject(
            "unsupported_version",
            "This server speaks protocol v2; update the app.",
        );
        return None;
    }

    let row: Option<(i64, String, String, String)> =
        match sqlx::query_as("SELECT id, code, name, gm_token_hash FROM campaigns WHERE code = ?")
            .bind(&hello.code)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(row) => row,
            Err(err) => {
                tracing::error!(error = %err, "hello_db_error");
                let _ = tx.send(Message::Close(None));
                return None;
            }
        };
    let Some((campaign_id, code, name, token_hash)) = row else {
        tracing::warn!(%ip, role = hello.role.as_str(), "unknown_campaign");
        reject("no_campaign", "Unknown campaign code.");
        return None;
    };
    if hello.role == Role::Gm {
        let token_ok = hello
            .gm_token
            .as_deref()
            .is_some_and(|token| verify_token(token, &token_hash));
        if !token_ok {
            tracing::warn!(campaign_id, %ip, via = "ws", "bad_gm_token");
            reject("forbidden", "Bad GM token.");
            return None;
        }
    }

    let role = hello.role;
    let session = Session {
        state: state.clone(),
        tx: tx.clone(),
        code: code.clone(),
        member_id: 0, // set just below, once the room hands out an id
        campaign_id,
        role,
    };
    // Welcome is queued BEFORE joining the room, so no broadcast can overtake it.
    session.send(json!({
        "v": 2, "type": "welcome",
        "campaign": { "code": code, "name": name },
        "role": role.as_str(),
    }));
    let member = Member {
        role,
        campaign_id,
        tx: tx.clone(),
        char_ids: HashSet::new(),
    };
    let member_id = state.rooms.add(&code, member);
    let session = Session {
        member_id,
        ..session
    };
    tracing::info!(campaign_id, role = role.as_str(), %ip, "ws_hello");

    // Players never get the roster. No presence on a player hello either: the
    // session holds no character until its first `share`.
    if role == Role::Gm {
        match build_roster(state, campaign_id, &code).await {
            Ok(roster) => session.send(roster),
            Err(err) => {
                tracing::error!(error = %err, campaign_id, "roster_db_error");
                state.rooms.remove(&code, member_id);
                let _ = tx.send(Message::Close(None));
                return None;
            }
        }
    }
    Some(session)
}

/// Main loop, then leave the room and report presence.
async fn run_session(session: &Session, stream: &mut SplitStream<WebSocket>) {
    let started = Instant::now();
    let max_bytes = session.state.config.max_message_bytes;
    let closed_by = loop {
        let msg = match receive(stream, max_bytes).await {
            Incoming::Frame(msg) => msg,
            Incoming::Bad(code, message) => {
                tracing::warn!(
                    stage = "loop",
                    reason = code,
                    campaign_id = session.campaign_id,
                    "bad_frame"
                );
                session.error(code, &message);
                continue;
            }
            Incoming::Closed => break "client",
        };
        let flow = match msg.get("type").and_then(Value::as_str) {
            Some("ping") => {
                session.send(json!({ "v": 2, "type": "pong" }));
                Flow::Continue
            }
            Some("share") => handle_share(session, msg).await,
            Some("unshare") => handle_unshare(session, msg).await,
            _ => {
                // The type is client-controlled text: keep it out of the log.
                tracing::warn!(
                    stage = "loop",
                    reason = "unknown_type",
                    campaign_id = session.campaign_id,
                    "bad_frame"
                );
                let shown = python_repr(msg.get("type"));
                session.error("unknown_type", &format!("Unknown message type: {shown}."));
                Flow::Continue
            }
        };
        if let Flow::Close = flow {
            let _ = session.tx.send(Message::Close(None));
            break "server";
        }
    };

    let rooms = &session.state.rooms;
    let Some(member) = rooms.remove(&session.code, session.member_id) else {
        return;
    };
    tracing::info!(
        campaign_id = session.campaign_id,
        role = session.role.as_str(),
        chars = member.char_ids.len(),
        closed_by,
        duration_s = started.elapsed().as_secs_f32(),
        "ws_closed"
    );
    // Only report a character offline if NO other live socket still holds it.
    // A reconnecting phone opens its new socket (and re-shares) before the
    // server notices the old one died; reporting unconditionally would mark an
    // actively-sharing character offline with nothing to flip it back.
    let still_online = rooms.online_char_ids(&session.code);
    let mut offline: Vec<&String> = member.char_ids.difference(&still_online).collect();
    offline.sort();
    for char_id in offline {
        let presence = json!({ "v": 2, "type": "presence", "charId": char_id, "online": false });
        rooms.notify_gms(&session.code, &presence);
    }
}

/// UPSERT the character's latest projection and stream it to the GMs.
///
/// Any authenticated member may share any charId: the join code is the room
/// capability and a room is one write domain (protocol §7).
async fn handle_share(session: &Session, msg: Value) -> Flow {
    let campaign_id = session.campaign_id;
    let Ok(share) = serde_json::from_value::<Share>(msg) else {
        tracing::warn!(
            stage = "share",
            reason = "bad_share",
            campaign_id,
            "bad_frame"
        );
        session.error("bad_share", "Invalid share message.");
        return Flow::Continue;
    };
    match upsert_projection(session, &share).await {
        Ok(Some(new_slot)) => {
            session
                .state
                .rooms
                .set_held(&session.code, session.member_id, &share.char_id, true);
            tracing::info!(
                campaign_id,
                char = mask_char_id(&share.char_id),
                role = session.role.as_str(),
                new_slot,
                "share"
            );
            Flow::Continue
        }
        Ok(None) => Flow::Continue, // refused (campaign full); error already sent
        // The GM deleted the campaign while this socket was open: the insert
        // hits the foreign key. Say so and close instead of crashing.
        Err(sqlx::Error::Database(err)) if err.is_foreign_key_violation() => {
            tracing::warn!(campaign_id, "share_on_deleted_campaign");
            session.error("no_campaign", "Unknown campaign code.");
            Flow::Close
        }
        Err(err) => {
            tracing::error!(error = %err, campaign_id, "share_db_error");
            Flow::Close
        }
    }
}

/// `Ok(Some(new_slot))` when stored and broadcast, `Ok(None)` when refused
/// because the roster is full.
async fn upsert_projection(session: &Session, share: &Share) -> sqlx::Result<Option<bool>> {
    let state = &session.state;
    let campaign_id = session.campaign_id;
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM projections WHERE campaign_id = ? AND char_id = ?")
            .bind(campaign_id)
            .bind(&share.char_id)
            .fetch_optional(&state.pool)
            .await?;
    let new_slot = exists.is_none();
    // A NEW slot is refused at capacity; updating an existing one always
    // passes (the cap bounds rows, not writes).
    if new_slot {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM projections WHERE campaign_id = ?")
                .bind(campaign_id)
                .fetch_one(&state.pool)
                .await?;
        if count >= state.config.max_projections_per_campaign {
            tracing::warn!(
                campaign_id,
                slots = count,
                char = mask_char_id(&share.char_id),
                "campaign_full"
            );
            session.error("campaign_full", "This campaign's roster is full.");
            return Ok(None);
        }
    }

    let ts = now_ms();
    // Compact JSON, key order and non-ASCII preserved (serde_json's
    // `preserve_order` feature).
    let payload = Value::Object(share.character.clone()).to_string();
    sqlx::query(
        "INSERT INTO projections (campaign_id, char_id, payload, updated_at, owner)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (campaign_id, char_id) DO UPDATE SET
             payload = excluded.payload,
             updated_at = excluded.updated_at,
             owner = excluded.owner", // a re-share by the other role flips it
    )
    .bind(campaign_id)
    .bind(&share.char_id)
    .bind(&payload)
    .bind(ts)
    .bind(session.role.as_str())
    .execute(&state.pool)
    .await?;

    let update = json!({
        "v": 2, "type": "update",
        "charId": share.char_id,
        "character": share.character,
        "updatedAt": ts,
        "owner": session.role.as_str(),
    });
    state.rooms.notify_gms(&session.code, &update);
    Ok(Some(new_slot))
}

/// Purge the character's projection (right to erasure) and tell the GMs.
/// Also the GM's kick. Idempotent: unsharing nothing is not an error.
async fn handle_unshare(session: &Session, msg: Value) -> Flow {
    let campaign_id = session.campaign_id;
    let Ok(unshare) = serde_json::from_value::<Unshare>(msg) else {
        tracing::warn!(
            stage = "unshare",
            reason = "bad_unshare",
            campaign_id,
            "bad_frame"
        );
        session.error("bad_unshare", "Invalid unshare message.");
        return Flow::Continue;
    };
    let result = sqlx::query("DELETE FROM projections WHERE campaign_id = ? AND char_id = ?")
        .bind(campaign_id)
        .bind(&unshare.char_id)
        .execute(&session.state.pool)
        .await;
    let deleted = match result {
        Ok(done) => done.rows_affected(),
        Err(err) => {
            tracing::error!(error = %err, campaign_id, "unshare_db_error");
            return Flow::Close;
        }
    };
    // The sender no longer holds it. (When kicking someone else's entry this
    // is a no-op: the kicked socket keeps its claim, and its eventual
    // disconnect sends a presence the GM ignores.)
    let rooms = &session.state.rooms;
    rooms.set_held(&session.code, session.member_id, &unshare.char_id, false);
    tracing::info!(
        campaign_id,
        char = mask_char_id(&unshare.char_id),
        deleted,
        "unshare"
    );
    if deleted > 0 {
        let remove = json!({ "v": 2, "type": "remove", "charId": unshare.char_id });
        rooms.notify_gms(&session.code, &remove);
    }
    Flow::Continue
}

async fn build_roster(state: &AppState, campaign_id: i64, code: &str) -> sqlx::Result<Value> {
    let rows: Vec<(String, String, i64, String)> = sqlx::query_as(
        "SELECT char_id, payload, updated_at, owner FROM projections WHERE campaign_id = ?",
    )
    .bind(campaign_id)
    .fetch_all(&state.pool)
    .await?;
    let online = state.rooms.online_char_ids(code);
    let characters: Vec<Value> = rows
        .into_iter()
        .map(|(char_id, payload, updated_at, owner)| {
            // Stored by us, so it parses; `Null` only if someone hand-edited the DB.
            let character: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
            let is_online = online.contains(&char_id);
            json!({
                "charId": char_id,
                "character": character,
                "online": is_online,
                "updatedAt": updated_at,
                "owner": if owner == "gm" { "gm" } else { "player" },
            })
        })
        .collect();
    Ok(json!({ "v": 2, "type": "roster", "characters": characters }))
}

/// Render a JSON value the way Python's `repr` showed it in the old error text.
fn python_repr(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => format!("'{s}'"),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::UnboundedReceiver;

    fn member(role: Role) -> (Member, UnboundedReceiver<Message>) {
        let (tx, rx) = unbounded_channel();
        (
            Member {
                role,
                campaign_id: 1,
                tx,
                char_ids: HashSet::new(),
            },
            rx,
        )
    }

    #[test]
    fn dead_gm_is_evicted_and_live_gm_still_notified() {
        let rooms = Rooms::default();
        let (dead, dead_rx) = member(Role::Gm);
        let (live, mut live_rx) = member(Role::Gm);
        drop(dead_rx); // the dead socket's writer is gone
        rooms.add("ROOM1234", dead);
        let live_id = rooms.add("ROOM1234", live);

        let presence = json!({ "v": 2, "type": "presence", "charId": "c1", "online": true });
        rooms.notify_gms("ROOM1234", &presence); // must not panic

        let ids: Vec<u64> = rooms.rooms.lock().unwrap()["ROOM1234"]
            .keys()
            .copied()
            .collect();
        assert_eq!(ids, vec![live_id]);
        let Ok(Message::Text(text)) = live_rx.try_recv() else {
            panic!("live GM got nothing")
        };
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), presence);
    }

    #[test]
    fn notify_empty_room_is_noop() {
        Rooms::default().notify_gms("NOROOM", &json!({}));
    }

    #[test]
    fn online_char_ids_is_union_over_members() {
        let rooms = Rooms::default();
        let (a, _ra) = member(Role::Player);
        let (b, _rb) = member(Role::Player);
        let (gm, _rg) = member(Role::Gm);
        let (a, b, gm) = (rooms.add("R", a), rooms.add("R", b), rooms.add("R", gm));
        rooms.set_held("R", a, "c1", true);
        rooms.set_held("R", a, "c2", true);
        rooms.set_held("R", b, "c2", true); // same char, reconnecting second socket
        rooms.set_held("R", gm, "pnj1", true);
        let set = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<HashSet<_>>();

        assert_eq!(rooms.online_char_ids("R"), set(&["c1", "c2", "pnj1"]));
        rooms.remove("R", a);
        assert_eq!(rooms.online_char_ids("R"), set(&["c2", "pnj1"]));
        assert!(Rooms::default().online_char_ids("EMPTY").is_empty());
    }
}
