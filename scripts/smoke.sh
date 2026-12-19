#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SPOOL_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

TMP_DIR="$(mktemp -d)"
SERVER_PID=""

cleanup() {
  if [[ -n "${SERVER_PID}" ]]; then
    kill "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
BASE_URL="http://127.0.0.1:${PORT}"

export SPOOL_SMOKE_TOKEN="smoke-secret-token"

cat > "${TMP_DIR}/spool.yaml" <<EOF
data_dir: ${TMP_DIR}/data
bind: 127.0.0.1:${PORT}
tokens:
  - name: smoke
    token_env: SPOOL_SMOKE_TOKEN
    read: [""]
    write: [""]
EOF

(cd "${SPOOL_DIR}" && cargo build --quiet --bin spool)
SPOOL_BIN="${SPOOL_DIR}/target/debug/spool"

"${SPOOL_BIN}" serve --config "${TMP_DIR}/spool.yaml" >"${TMP_DIR}/server.log" 2>&1 &
SERVER_PID=$!

# Wait for /healthz
for _ in $(seq 1 50); do
  if curl -fsS "${BASE_URL}/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
curl -fsS "${BASE_URL}/healthz" >/dev/null

AUTH_HEADER="Authorization: Bearer ${SPOOL_SMOKE_TOKEN}"

assert_status() {
  local expected="$1"
  local actual="$2"
  local label="$3"
  if [[ "${actual}" != "${expected}" ]]; then
    echo "FAIL [${label}]: expected HTTP ${expected}, got ${actual}" >&2
    exit 1
  fi
  echo "OK   [${label}]: HTTP ${actual}"
}

# 1. Create-if-absent -> 201
STATUS="$(curl -sS -o /dev/null -D "${TMP_DIR}/h1" -w '%{http_code}' \
  -X PUT -H "${AUTH_HEADER}" -H 'If-None-Match: *' \
  --data-binary 'v1' \
  "${BASE_URL}/o/demo/item.md")"
assert_status 201 "${STATUS}" "create-if-absent"

ETAG1="$(awk -F': ' 'tolower($1)=="etag" {gsub(/\r/, "", $2); print $2}' "${TMP_DIR}/h1")"
if [[ -z "${ETAG1}" ]]; then
  echo "FAIL: missing ETag header on 201" >&2
  exit 1
fi

# 2. Repeat create-if-absent -> 412
STATUS="$(curl -sS -o "${TMP_DIR}/b2" -w '%{http_code}' \
  -X PUT -H "${AUTH_HEADER}" -H 'If-None-Match: *' \
  --data-binary 'v2' \
  "${BASE_URL}/o/demo/item.md")"
assert_status 412 "${STATUS}" "create-if-absent conflict"
if [[ "$(cat "${TMP_DIR}/b2")" != "v1" ]]; then
  echo "FAIL: 412 body did not return current content 'v1'" >&2
  exit 1
fi

# 3. Stale If-Match -> 412
STALE_ETAG='"0000000000000000000000000000000000000000000000000000000000000000"'
STATUS="$(curl -sS -o /dev/null -w '%{http_code}' \
  -X PUT -H "${AUTH_HEADER}" -H "If-Match: ${STALE_ETAG}" \
  --data-binary 'v2' \
  "${BASE_URL}/o/demo/item.md")"
assert_status 412 "${STATUS}" "stale If-Match"

# 4. Correct If-Match -> 200
STATUS="$(curl -sS -o /dev/null -D "${TMP_DIR}/h4" -w '%{http_code}' \
  -X PUT -H "${AUTH_HEADER}" -H "If-Match: ${ETAG1}" \
  --data-binary 'v2' \
  "${BASE_URL}/o/demo/item.md")"
assert_status 200 "${STATUS}" "matching If-Match"

# 5. List
STATUS="$(curl -sS -o "${TMP_DIR}/list.json" -w '%{http_code}' \
  -H "${AUTH_HEADER}" \
  "${BASE_URL}/o?prefix=demo/")"
assert_status 200 "${STATUS}" "list"
python3 - "${TMP_DIR}/list.json" <<'PY'
import json, sys
items = json.load(open(sys.argv[1]))
keys = [x["key"] for x in items]
assert keys == ["demo/item.md"], f"unexpected keys: {keys}"
PY
echo "OK   [list content]: demo/item.md"

# 6. Events long-poll returns both writes
STATUS="$(curl -sS -o "${TMP_DIR}/events.json" -w '%{http_code}' \
  -H "${AUTH_HEADER}" \
  "${BASE_URL}/events?prefix=demo/&since=0&wait=2")"
assert_status 200 "${STATUS}" "events long-poll"
python3 - "${TMP_DIR}/events.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1]))
assert data["cursor"] == 2, f"unexpected cursor: {data}"
events = data["events"]
assert len(events) == 2, f"expected 2 events, got {len(events)}"
assert [e["seq"] for e in events] == [1, 2], f"unexpected seqs: {events}"
assert all(e["key"] == "demo/item.md" and e["op"] == "put" for e in events), events
PY
echo "OK   [events long-poll]: 2 put events returned"

echo "ALL SMOKE CHECKS PASSED"
