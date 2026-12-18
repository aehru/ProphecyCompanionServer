//! Shared test helpers: a real server on a random port with a temp database,
//! and a tiny WebSocket client.
#![allow(dead_code)] // each test file uses a different subset

use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prophecy_companion_server::{Config, build_app, serve};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub const TOKEN: &str = "gm-secret-token";

pub struct TestServer {
    pub base: String,
    pub db_path: PathBuf,
    pub http: reqwest::Client,
    // Kept alive for the test's duration; the directory is deleted on drop.
    _dir: tempfile::TempDir,
}

/// Start a fresh server. Small limits keep the cap tests fast; every other
/// test fits under them.
pub async fn start() -> TestServer {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    start_on(dir, db_path).await
}

/// Start a server on an existing database file inside `dir`.
pub async fn start_on(dir: tempfile::TempDir, db_path: PathBuf) -> TestServer {
    let config = Config {
        database_url: db_path.to_str().unwrap().to_owned(),
        max_projections_per_campaign: 3,
        create_limit_per_hour: 5,
        ..Config::default()
    };
    let app = build_app(config).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Runs until the test's runtime shuts down.
    tokio::spawn(serve(listener, app, std::future::pending()));
    TestServer {
        base: format!("http://{addr}"),
        db_path,
        http: reqwest::Client::new(),
        _dir: dir,
    }
}

impl TestServer {
    pub async fn create_campaign(&self, name: &str, token: &str) -> Value {
        let r = self.post_campaign(name, token).await;
        assert_eq!(r.status(), 201);
        r.json().await.unwrap()
    }

    pub async fn post_campaign(&self, name: &str, token: &str) -> reqwest::Response {
        let body = json!({ "name": name, "gmToken": token });
        self.http
            .post(format!("{}/campaigns", self.base))
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    pub async fn delete_campaign(&self, code: &str, token: &str) -> reqwest::Response {
        self.http
            .delete(format!("{}/campaigns/{code}", self.base))
            .json(&json!({ "gmToken": token }))
            .send()
            .await
            .unwrap()
    }

    /// A second connection to the server's database file.
    pub async fn db(&self) -> sqlx::SqlitePool {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&self.db_path);
        sqlx::SqlitePool::connect_with(options).await.unwrap()
    }

    /// A campaign's join code.
    pub async fn code(&self) -> String {
        self.create_campaign("Table", TOKEN).await["code"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    pub async fn ws(&self) -> Ws {
        let url = format!("{}/ws", self.base.replace("http://", "ws://"));
        let (stream, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        Ws(stream)
    }

    /// A GM socket past its hello; returns it with the roster it received.
    pub async fn gm(&self, code: &str) -> (Ws, Value) {
        let mut gm = self.ws().await;
        gm.send(hello_gm(code, TOKEN)).await;
        assert_eq!(gm.recv().await["type"], "welcome");
        let roster = gm.recv().await;
        assert_eq!(roster["type"], "roster");
        (gm, roster)
    }

    /// A player socket past its hello.
    pub async fn player(&self, code: &str) -> Ws {
        let mut player = self.ws().await;
        player.send(hello_player(code)).await;
        assert_eq!(player.recv().await["type"], "welcome");
        player
    }

    /// The roster as a fresh GM connection sees it.
    pub async fn roster(&self, code: &str) -> Vec<Value> {
        let (gm, roster) = self.gm(code).await;
        gm.close().await;
        roster["characters"].as_array().unwrap().clone()
    }
}

pub struct Ws(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Ws {
    pub async fn send(&mut self, message: Value) {
        self.0
            .send(Message::text(message.to_string()))
            .await
            .unwrap();
    }

    pub async fn send_raw(&mut self, message: Message) {
        self.0.send(message).await.unwrap();
    }

    /// Next JSON frame; fails the test after 5 s instead of hanging.
    pub async fn recv(&mut self) -> Value {
        match self.next().await {
            Some(Message::Text(text)) => serde_json::from_str(&text).unwrap(),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    /// Next frame or `None` once the socket is closed, with a 5 s timeout.
    pub async fn next(&mut self) -> Option<Message> {
        let next = tokio::time::timeout(Duration::from_secs(5), self.0.next());
        match next.await.expect("timed out waiting for a frame") {
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => None,
            Some(Ok(message)) => Some(message),
        }
    }

    pub async fn ping(&mut self) {
        self.send(json!({ "v": 2, "type": "ping" })).await;
        assert_eq!(self.recv().await, json!({ "v": 2, "type": "pong" }));
    }

    /// Close and wait for the server to acknowledge, so its cleanup has run.
    pub async fn close(mut self) {
        let _ = self.0.close(None).await;
        while let Ok(Some(Ok(_))) =
            tokio::time::timeout(Duration::from_secs(5), self.0.next()).await
        {}
    }
}

pub fn hello_gm(code: &str, token: &str) -> Value {
    json!({ "v": 2, "type": "hello", "role": "gm", "code": code, "gmToken": token })
}

pub fn hello_player(code: &str) -> Value {
    json!({ "v": 2, "type": "hello", "role": "player", "code": code })
}

pub fn share(char_id: &str, character: Value) -> Value {
    json!({ "v": 2, "type": "share", "charId": char_id, "character": character })
}

pub fn unshare(char_id: &str) -> Value {
    json!({ "v": 2, "type": "unshare", "charId": char_id })
}

pub fn offline(char_id: &str) -> Value {
    json!({ "v": 2, "type": "presence", "charId": char_id, "online": false })
}
