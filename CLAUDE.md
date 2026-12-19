# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

`spool` is a single-binary document store with S3-like semantics (string keys, BLAKE3 strong ETags, `If-Match` / `If-None-Match: *` conditional writes, prefix listing, reflog history/restore, append-only log entries, event stream). It exposes a REST API and an MCP server on the same port. `spool-client` is a typed Rust client for it. spool knows nothing about its users; the weftline ↔ oh-my-herdr integration lives in the separate `omh-bridge` repo, not here.

README.md is the authoritative spec for the wire contract (status codes, headers, JSON shapes, MCP tool error payloads, permission semantics). Keep it in sync when behavior changes.

## Commands

Toolchain is pinned in `rust-toolchain.toml` (1.99.1, edition 2024, with rustfmt + clippy).

```sh
cargo build --release
cargo test --workspace
cargo test -p spool --test http                    # one integration test file (http | mcp | store)
cargo test -p spool --test http some_test_name     # one test
cargo test -p spool --lib store::                  # unit tests inside src/ (e.g. store crash-recovery tests)
cargo test -p spool-client                         # client tests (spin up an in-process spool server)
cargo clippy --workspace --all-targets
cargo fmt --all
bash scripts/smoke.sh                              # end-to-end against the real binary (needs curl, python3)
cargo run --bin spool -- serve --config examples/spool.yaml
```

Workspace lints deny `unsafe_code`, `clippy::await_holding_lock`, `dbg_macro`, and `todo`.

## Architecture

Two crates in a Cargo workspace (`crates/*`):

- **`crates/spool`** — library + `spool serve --config` binary (`main.rs` loads `Config`, opens `Store`, serves `http::router`).
- **`crates/spool-client`** — reqwest-based client: REST ops, `update`/`update_with_retries` (read-modify-write loop on 412), and `watch()` → `EventStream`, a long-poll consumer that tracks its own cursor and retries only `Error::is_retryable` errors. Its tests depend on `spool` as a dev-dependency and run a real in-process server.

### Request path

`http::router` mounts all REST routes **and** the MCP service (`/mcp`, rmcp Streamable HTTP) under one `auth::require_auth` middleware plus `DefaultBodyLimit`; only `/healthz` and the static UI (`/ui`, gated by `config.ui`) are outside it. The middleware inserts an `auth::Caller` into request extensions; MCP tools recover it via `extract_caller` from the rmcp request context's HTTP `Parts`. So HTTP handlers and MCP tools are two thin front-ends over the same `Store`, and **each must perform its own `caller.can_read` / `can_write` checks** — the store itself has no notion of permissions.

Authorization is prefix-based on path-segment boundaries (`auth::prefix_matches`): `""` matches everything, otherwise `k == p` or `k` starts with `p/`. Read and write are independent. A recurring rule across both front-ends: conflict responses (412 / 409, MCP conflict errors) include current `etag`/`content`/`count` **only if the caller can read the key** — see `map_store_error` (http) and `map_store_tool_error` (mcp), which take a `can_read` flag. Events are filtered per-event against both the requested prefix and the caller's read prefixes (`http/events.rs`).

### Store (`crates/spool/src/store/`)

`store/mod.rs` is the core; read its module doc before changing anything there. Key points:

- On-disk layout under `data_dir`: `objects/<2>/<rest>` (content-addressed by BLAKE3), `refs/<key>` (current hash), `reflog/<key>` (`seq hash at` lines, `-` = delete tombstone), `events.log` (JSON lines, global `seq`), `tmp/`, and `LOCK` (exclusive advisory lock; a second process fails to open).
- All writes are serialized by one store-wide async `Mutex<WriteState>` (holds `tip_seq`) so precondition checks and seq assignment are linearizable; blocking FS work runs in `spawn_blocking`. An in-memory `index` (`RwLock<BTreeMap>`) serves `list`.
- Strict commit order: object fsync → `events.log` append+fsync (**the commit point**) → atomic `refs/` write → `reflog/` append → notify watchers via a `tokio::sync::watch` channel. Any failure at/after the commit point poisons the store (`StoreError::Corrupt`) until reopened.
- `Store::open` recovers: repairs/truncates the `events.log` tail, then reconciles `refs/` and `reflog/` from `events.log`, then rebuilds the index. `events.log` is the source of truth.
- Crash-recovery is tested with `#[cfg(test)]` fail points (`FailPoint`, `set_fail_point`) in the unit tests at the bottom of `store/mod.rs`.
- `store/io.rs` has the durable primitives (`write_atomic` via `tmp/` + rename + dir fsync, `append_line`); `key.rs` validates keys; `frontmatter.rs` enforces/summarizes YAML frontmatter for `.md` documents.
- Semantics to preserve: identical-content writes are no-ops (same ETag, no event/reflog entry); a key cannot coexist with an ancestor or descendant key (409); deletes write tombstones and old objects remain for `restore`.

### Events

`http/events.rs` serves both SSE (no `wait`) and JSON long-poll (`wait`, clamped 0–60s). It subscribes to the watch channel *before* replaying from `events.log` so nothing is missed; the long-poll `cursor` never advances past the last event actually returned. No `since` and no `Last-Event-ID` means start at the current tip.

### Web UI

`http/ui.rs` serves `http/ui/{index.html,app.js,app.css}` via `include_str!` (edit those files directly; no build step, no dependencies). It is a plain-JS client of the REST API using the user's pasted bearer token, so it adds no server-side permission logic. Keep it read-only (GET only), keep the CSP free of `'unsafe-inline'` (no inline scripts/styles/handlers), and render server data with `textContent`, never `innerHTML`. Events use long-poll because `EventSource` can't send `Authorization`.

### Testing pattern

Integration tests (`crates/spool/tests/{http,mcp,store}.rs`, `crates/spool-client/tests/client.rs`) build a `Config` directly with `ResolvedToken`s (typically an all-access `admin` and a narrowly scoped token), open a `Store` in a `TempDir`, bind `router(...)` to `127.0.0.1:0`, and talk to it over real HTTP.
