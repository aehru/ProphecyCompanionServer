# TODO — known issues to dig & fix

From the 2026-07 code review. The four critical ones (dead-GM-socket eviction,
roster-slot cap, create rate-limit, single timing-safe token verify) are fixed;
these remain, roughly ordered by value.

## Correctness

- [x] **`share` against a deleted campaign** now sends `no_campaign` and closes
  (fixed in the Rust port; `unshare` there is a harmless no-op).

## Security / abuse

- [ ] **Rate-limit `hello` and `DELETE /campaigns/{code}`.** Both are
  unauthenticated probes; `no_campaign` (404) vs `forbidden` (403) is an
  existence oracle for join codes. Reuse `SlidingWindowLimiter` keyed on IP.
- [ ] **Forwarded headers.** Rate limiting keys on the socket peer IP — behind a
  reverse proxy that's the proxy. Honour `X-Forwarded-For` **only** when a
  trusted-proxy flag is set (`PCS_TRUSTED_PROXY`).
- [ ] **Limiter is single-process.** Fine for one process + SQLite; a
  multi-worker/multi-instance deploy needs a shared store (redis) or a
  proxy-level limiter instead.
- [ ] **Idle-campaign retention.** Hosted instance accumulates dead campaigns
  forever. Auto-purge campaigns with no connection for N days (config), and
  document it in the privacy story.

## Ops

- [x] **Dockerfile `HEALTHCHECK`** hitting `/healthz`.
- [x] **TLS deployment** — `docker-compose.prod.yml` + `Caddyfile` (auto Let's
  Encrypt, WS proxying); README deploy section split LAN vs public.

## Code quality (minor)

- [ ] Default DB path is relative to the working directory: fine from a
  terminal, surprising if the binary is ever launched from a shortcut. Consider
  a per-user data dir as the default.
