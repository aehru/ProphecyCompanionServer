# Prophecy Companion Server

Live campaign relay for the [Prophecy companion app](https://github.com/aehru/ProphecyCompanionApp).
A Game Master creates a campaign, players join with a code and share a **minimized,
read-only projection** of their character; the GM sees a live roster. The full
character sheet never leaves the player's device — see the app repo's
`docs/campaign-protocol.md` for the wire contract this implements (protocol v2).

Self-hostable: **one program, no runtime to install.** The SQLite database is
built in and created on first start, so a GM can run it on any computer at the
table and keep their data in-house.

## Run it at your table (LAN)

The server is meant for the local network your players are on (same Wi-Fi).

1. **Install** — from the [latest release](https://github.com/aehru/ProphecyCompanionServer/releases/latest):
   - Windows: download the `.msi` and run it, or in PowerShell:
     `powershell -ExecutionPolicy Bypass -c "irm https://github.com/aehru/ProphecyCompanionServer/releases/latest/download/prophecy-companion-server-installer.ps1 | iex"`
   - macOS / Linux:
     `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/aehru/ProphecyCompanionServer/releases/latest/download/prophecy-companion-server-installer.sh | sh`
2. **Start** — open a terminal and run `prophecy-companion-server`. Leave the
   window open during the session; `Ctrl+C` stops it. The database is created in
   a `data` folder inside the directory you started it from — start it from the
   same place each time to keep your campaigns.
3. **Connect** — find this computer's local IP address (e.g. `192.168.1.20`) and
   enter `192.168.1.20:8000` as the server in the app. The first time, your OS
   firewall may ask whether to allow incoming connections on private networks:
   allow it.

Plain `ws://`/`http://` is used on the LAN, which the app picks automatically
for a bare IP, `localhost` or a `.local` name.

### With Docker

```bash
docker compose up -d
```

Serves on `:8000`; SQLite lives on the `pcs-data` volume, and a `HEALTHCHECK`
runs `prophecy-companion-server --healthcheck` against `/healthz`. The image is
distroless (no shell); it runs as UID 1000 so volumes created by the earlier
Python image stay writable.

### Hosted instance (domain + TLS)

Not a self-hosting setup we document for GMs, but kept for the hosted
community instance: `docker-compose.prod.yml` puts the server behind
[Caddy](https://caddyserver.com/), which handles Let's Encrypt and WebSockets.

```bash
PCS_DOMAIN=play.example.org docker compose -f docker-compose.prod.yml up -d --build
```

## API

- `POST /campaigns` `{name, gmToken}` → `201 {campaignId, code}`. Only a SHA-256
  hash of the GM token is stored; it is checked in constant time. Rate-limited
  per client IP.
- `DELETE /campaigns/{code}` `{gmToken}` → `204` (`403` bad token, `404`
  unknown code); the campaign's projections go with it.
- `GET /healthz` → `{"ok": true}`.
- `WS /ws` — `hello` → `welcome`; a GM then receives the persisted `roster` and
  a live `update` / `remove` / `presence` stream. Any member `share`s projections
  (latest-only UPSERT, one socket may hold several characters; a GM share is a
  PNJ, `owner: "gm"`) and `unshare`s them (purges the row; also the GM's kick).
  `ping`/`pong`. Frames over `PCS_MAX_MESSAGE_BYTES` are rejected before
  parsing; new roster slots are refused past `PCS_MAX_PROJECTIONS_PER_CAMPAIGN`.

## Configuration

Environment variables with a `PCS_` prefix (or a `.env` file next to where the
server starts):

| Var | Default | Purpose |
|-----|---------|---------|
| `PCS_DATABASE_URL` | `sqlite+aiosqlite:///./data/prophecy.db` | SQLite file. A plain path works too; the old SQLAlchemy form is still accepted. |
| `PCS_HOST` / `PCS_PORT` | `0.0.0.0` / `8000` | Bind address. |
| `PCS_LOG_LEVEL` | `INFO` | `TRACE`, `DEBUG`, `INFO`, `WARN`, `ERROR`. |
| `PCS_CODE_LENGTH` | `8` | Join-code length (Crockford base32). |
| `PCS_MAX_MESSAGE_BYTES` | `65536` | Max accepted WS frame size. |
| `PCS_MAX_PROJECTIONS_PER_CAMPAIGN` | `16` | Roster slots per campaign. |
| `PCS_CREATE_LIMIT_PER_HOUR` | `20` | Campaign creations per client IP per hour. |

`PCS_AUTO_CREATE` from the Python version is ignored: migrations always run at
startup. A database created by the Python server opens as-is.

## Logging

Plain single lines on stdout; fields are `key=value`:

```
2026-12-07T20:52:32Z  INFO prophecy_companion_server::ws: share campaign_id=1 char="aaaaaa~" role="player" new_slot=true
```

Two values are capabilities, not identifiers, and never appear in full: the
**join code** (lines carry the internal `campaign_id` instead) and the
**`charId`** (truncated to 6 chars). GM tokens and character payloads are never
logged. Client IPs are, for the abuse trail.

## Develop

Rust stable (edition 2024) · axum · tokio · sqlx (SQLite, embedded migrations) ·
serde · tracing · [dist](https://opensource.axo.dev/cargo-dist/) for releases.

```bash
cargo run                         # serve on :8000 with ./data/prophecy.db
cargo test                        # unit + integration tests (temp DB, random port)
cargo fmt && cargo clippy --all-targets -- -D warnings
```

- `src/ws.rs` holds the protocol; `tests/ws.rs` is its behavioural spec.
- Schema changes: add `migrations/NNNN_name.sql` (never edit an applied one).
  They are compiled into the binary.
- Releases: bump `version` in `Cargo.toml`, then push a `vX.Y.Z` tag —
  `.github/workflows/release.yml` (generated by `dist generate`, don't hand-edit)
  builds Windows (MSI), macOS (arm64/x64), Linux (x64/aarch64) and the install
  scripts, and publishes a GitHub Release. The Docker image is published by
  `docker.yml` from the same tag.
