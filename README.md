# spool

`spool` is a single-binary document store with S3-like semantics: string keys, a strong `ETag` equal to the BLAKE3 hash of the content, conditional writes (`If-Match`, `If-None-Match: *`), prefix listing, reflog history and restore, append-only log entries, and an event stream (SSE or JSON long-poll). `spool-client` is a typed Rust client for it (REST operations, read-modify-write retries, and a long-polling event consumer that tracks its own cursor).

spool knows nothing about its users. The weftline ↔ oh-my-herdr integration (directory protocol, `omh-bridge`, weftline plugins) lives in the separate `omh-bridge` repository.

This repository is a Cargo workspace:

| Crate | What it is |
| --- | --- |
| `crates/spool` | The server binary (`spool serve --config`) and its library (store, HTTP, MCP, auth, events). |
| `crates/spool-client` | The typed REST client and event stream. |

## Build and test

Requires the pinned Rust toolchain in `rust-toolchain.toml` (1.99.1). From the repository root:

```sh
cargo build --release
cargo test --workspace
bash scripts/smoke.sh
```

`scripts/smoke.sh` builds the debug `spool` binary, starts a throwaway server on a free localhost port (needs `curl` and `python3`), and checks create-if-absent (201 then 412 with the current body), stale and matching `If-Match`, list, and events long-poll.

## Running spool

```sh
spool serve --config examples/spool.yaml
# or, from the workspace:
cargo run --bin spool -- serve --config examples/spool.yaml
```

The server logs to stdout (`RUST_LOG` sets the filter, default `info`) and shuts down cleanly on Ctrl-C or SIGTERM. It holds an exclusive lock on `<data_dir>/LOCK`; a second process opening the same directory fails to start, and the index and event sequence are rebuilt from disk on startup.

### Configuration (`spool.yaml`)

```yaml
data_dir: ./data
bind: 127.0.0.1:8787
max_body_bytes: 16777216
allowed_hosts:
  - localhost
  - 127.0.0.1
  - "[::1]"
tokens:
  - name: admin
    token_env: SPOOL_ADMIN_TOKEN
    read: [""]
    write: [""]
  - name: bridge-omh
    token_env: SPOOL_BRIDGE_TOKEN
    read: ["projects/omh/batches/"]
    write: ["projects/omh/batches/"]
  - name: lead-omh
    token_env: SPOOL_LEAD_TOKEN
    read: ["projects/omh/"]
    write: []
```

| Field | Default | What it does |
| --- | --- | --- |
| `data_dir` | required | Store directory. Holds `objects/`, `refs/`, `reflog/`, `events.log`, and `LOCK`; created if missing. |
| `bind` | `127.0.0.1:8787` | Listen address for HTTP and MCP. |
| `allowed_hosts` | `localhost`, `127.0.0.1`, `[::1]` | Host headers accepted by the `/mcp` endpoint. Add the host clients use for remote access. |
| `max_body_bytes` | `16777216` (16 MiB) | Maximum request body for HTTP and MCP. |
| `tokens` | required | Non-empty list of bearer tokens. |

Each token entry has:

| Field | What it does |
| --- | --- |
| `name` | Unique, non-empty token name (used in logs and error messages). |
| `token` **or** `token_env` | Exactly one. A literal secret (`token`) or the name of an environment variable holding it (`token_env`, recommended so secrets stay out of the file). The resolved value must be non-empty. |
| `read` | Key prefixes this token may read. Optional; omitted means none. `""` matches every key. |
| `write` | Key prefixes this token may write. Optional; omitted means none. `""` matches every key. |

Read and write are independent: a write prefix does not grant read access. Authorization is a plain string-prefix match (`key.starts_with(prefix)`), so **end prefixes with `/`** — `projects/omh` also matches `projects/omh2/...`, while `projects/omh/` does not. `append_log` checks write access on the target directory (the prefix with a trailing `/`), so `POST /log` at the root requires a write prefix of `""`.

### Keys, ETags, and frontmatter

- Keys are 1–512 bytes of `/`-separated segments; each segment is `[A-Za-z0-9._-]+`, with no empty segment, no leading or trailing `/`, and no `.` or `..` segment. Invalid keys return 400 (an MCP tool error).
- `ETag` is a strong tag: `"<64 lowercase hex>"`, the BLAKE3 hash of the raw bytes. HTTP headers carry it quoted; JSON fields carry the bare hex string.
- A `.md` document whose bytes start with `---\n` must have YAML frontmatter (a mapping closed by a `---` line), otherwise the write is rejected with 422 (an MCP tool error). Top-level scalar fields are summarized in list responses under `frontmatter`; sequences and nested maps are omitted. Other documents are stored as raw bytes.
- Writing content identical to the current content is idempotent: if the precondition is satisfied, the server returns the same ETag and emits no event or reflog entry.
- `data_dir` stores each distinct content once under `objects/<first2>/<rest>`, points `refs/<key>` at it, appends `reflog/<key>` lines (`seq hash at`, `-` for a delete tombstone), and appends mutation events to `events.log`. Deleting writes a tombstone; previous objects stay available for history and restore.

## REST API

All routes except `GET /healthz` require `Authorization: Bearer <token>`. A missing or unknown token returns `401` (with no `WWW-Authenticate` header); a valid token without permission returns `403`. Request bodies and responses are raw bytes unless noted.

| Method and path | Headers / body | Success | Errors |
| --- | --- | --- | --- |
| `GET /healthz` | none (unauthenticated) | `200` | — |
| `GET /o?prefix=` | optional `prefix` (default `""`) | `200` JSON `[{key, etag, updated_at, frontmatter}]`, sorted by key, filtered to readable keys | `401` |
| `GET /o/{key}`, `HEAD /o/{key}` | optional `If-None-Match: "<etag>"` or `*` | `200` with quoted `ETag` (HEAD has no body); `304` with `ETag` when `If-None-Match` matches | `404` absent, `403` unreadable, `400` bad key/header, `401` |
| `PUT /o/{key}` | raw body; `If-Match: "<etag>"` (or a list, or `*`) and/or `If-None-Match: *`, not both | `201` created, `200` updated, with quoted `ETag` | `412` precondition failed (current `ETag` and body when the key exists), `403`, `422` bad frontmatter, `400` bad key/header, `401` |
| `DELETE /o/{key}` | optional `If-Match` | `204` (also for an absent key with no precondition) | `412` (current `ETag` and body when it exists), `403`, `400`, `401` |
| `POST /o/{key}?op=str_replace` | JSON `{"old": "...", "new": "...", "if_match"?: "<etag>"}` | `200` JSON `{etag}` and `ETag` header | `409` JSON `{count, etag, content}` when `old` occurs 0 or more than once, `412` when `if_match` fails or the key is absent, `404` absent without `if_match`, `422` bad frontmatter, `403`, `400`, `401` |
| `POST /o/{key}?op=restore` | JSON `{"etag": "<etag>"}` | `200` JSON `{etag}` and `ETag` header, ref points back at that object | `404` unknown content, `422` bad frontmatter, `403`, `400`, `401` |
| `GET /history/{key}` | none | `200` JSON `[{seq, etag, at}]`, oldest first; `etag` is `null` for a delete tombstone | `403`, `400`, `401` |
| `POST /log`, `POST /log/{prefix}` | raw body | `201` JSON `{key, etag}` and `ETag` header; creates `<prefix>/<ULID>.md` (or `<ULID>.md` at the root) without modifying existing documents | `403`, `422` bad frontmatter, `400` bad prefix, `401` |
| `GET /events?prefix=&since=&wait=` | optional `prefix`, `since`, `wait` | `200` SSE stream, or JSON `{events, cursor}` when `wait` is given | `403` prefix unreadable, `400` bad `Last-Event-ID`, `401` |
| `/mcp` | Streamable HTTP (JSON-RPC) | MCP endpoint | `401` without a valid token |

Notes on conditional writes:

- `If-Match` uses strong comparison: weak tags (`W/"..."`) never match, and a list matches if any listed strong ETag equals the current one. `If-Match: *` requires the key to exist.
- `If-None-Match: *` is create-if-absent. On `PUT`, `If-None-Match` with anything else returns `400`, as does sending both `If-Match` and `If-None-Match`.
- A `412` response includes the current `ETag` and the current content as the body whenever the key exists, so a client can merge and retry.
- `str_replace` succeeds only when `old` is non-empty and occurs exactly once. A `409` body carries `count`, the current `etag`, and the current `content`.

### Events

Every event is `{seq, key, etag, op, at}` with `op` either `put` or `delete` (`etag` is `null` for a delete) and never contains content. `seq` is monotonic across restarts.

- **SSE** (no `wait`): the response is `text/event-stream`; each event has `id: <seq>`, `event: put|delete`, and `data: <event JSON>`, with a keep-alive every 15 seconds.
- **Long-poll** (`wait=<seconds>`): the wait is clamped to 0–60 seconds. If events after the cursor exist, the server returns `{events, cursor}` immediately; otherwise it holds the request until an event arrives or the wait expires, then returns `{events: [], cursor}` where `cursor` is the current tip. `wait=0` returns immediately.
- **Cursor:** pass the last `cursor` (or last event `seq`) as the next `since` to receive events with `seq > since`. Without `since`, the server uses `Last-Event-ID` if present; with neither, the stream or poll starts at the current tip and returns only new events. An invalid `Last-Event-ID` returns `400`.
- The server subscribes before replaying from disk, so no event is missed between replay and live delivery, and events are delivered at least once in `seq` order. The full `events.log` is kept; there is no retention or compaction.
- Permission is checked against the `prefix` query parameter, not per event. A token scoped to `proj/` must subscribe with `prefix=proj/` (an empty prefix requires read access to everything).

## MCP

The MCP server is mounted at `/mcp` (Streamable HTTP) behind the same bearer authentication, prefix permissions, and body limit as REST. Its `allowed_hosts` setting must include the hostname clients use in the `Host` header; the default covers localhost only. For remote access (for example over Tailscale), set `bind` to the reachable interface and add that hostname or address to `allowed_hosts` — the server itself speaks plain HTTP, so run it on loopback or behind a trusted tunnel.

| Tool | Parameters | Returns |
| --- | --- | --- |
| `list` | `prefix` (optional, default `""`) | JSON array `[{key, etag, updated_at, frontmatter}]`, filtered to keys your token can read |
| `read` | `key` | JSON `{key, etag, content}` |
| `write` | `key`, `content`, `if_match` (optional: an ETag hex string from `read`, or `"*"` to require the key to exist) | JSON `{etag}` |
| `create` | `key`, `content` | JSON `{etag}`; fails if the key already exists (create-if-absent) |
| `str_replace` | `key`, `old`, `new`, `if_match` (optional ETag) | JSON `{etag}`; `old` must occur exactly once |
| `append_log` | `prefix`, `content` | JSON `{key, etag}`; creates `<prefix>/<ULID>.md` |

Keys are always full spool keys, and permissions are enforced inside each tool. Success results carry the JSON above as text. Permission denials, missing keys, invalid keys/ETags/frontmatter, precondition failures, and 0/many-match `str_replace` failures return MCP tool errors (`isError: true`). On a conflict the error text is JSON with the current state so the caller can merge and retry in the same turn:

- precondition conflict with an existing key: `{"error": "...", "etag": "<hex>", "content": "<current text>"}`
- precondition conflict on an absent key: `{"error": "...", "etag": null, "content": null}`
- `str_replace` match failure: `{"error": "...", "count": <n>, "etag": "<hex>", "content": "<current text>"}`

### Claude Code setup

```sh
export SPOOL_TOKEN=...   # the token value
claude mcp add --transport http spool http://127.0.0.1:8787/mcp \
  --header "Authorization: Bearer $SPOOL_TOKEN"
```

Or as a project `.mcp.json` entry:

```json
{
  "mcpServers": {
    "spool": {
      "type": "http",
      "url": "http://127.0.0.1:8787/mcp",
      "headers": {
        "Authorization": "Bearer ${SPOOL_TOKEN}"
      }
    }
  }
}
```

Claude Code expands `${SPOOL_TOKEN}` from its environment at startup, so export the variable before launching `claude`. The name is only a convention: if your environment scrubs credential-shaped variables (`*_TOKEN`, `*_SECRET`, `*_KEY`), use a neutral name such as `SPOOL_MCP_AUTH` in both places (`... $SPOOL_MCP_AUTH` and `Bearer ${SPOOL_MCP_AUTH}`) and export that instead.

## Limitations and not yet done

- **No deployment or Tailscale setup.** `bind` is configurable and `allowed_hosts` allows non-local MCP hosts, but the server speaks plain HTTP with bearer tokens only, and no TLS, reverse proxy, or Tailscale packaging is included. Keep it on loopback or put it behind your own trusted tunnel.
- **Same-content writes are idempotent.** Writing bytes identical to the current content returns the same ETag and emits no event or reflog entry, so the event stream only reports actual changes.
- **Single process per `data_dir`; no event-log retention.** The store takes an exclusive lock, and `events.log` grows without compaction.
