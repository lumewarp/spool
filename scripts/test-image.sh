#!/usr/bin/env bash
# Test a built image as it will be published.
#
#   scripts/test-image.sh <image>
#
# Checks that it reports the version of this checkout, serves with a mounted
# config under the hardening flags below, and that /spool is a static binary
# that runs when copied into a glibc image (the COPY --from=... use).
set -euo pipefail
cd "$(dirname "$0")/.."

image="$1"
hardening=(--cap-drop ALL --security-opt no-new-privileges --read-only --pids-limit 512 --cpus 4)

cleanup=()
trap 'for command in "${cleanup[@]}"; do $command >/dev/null 2>&1 || true; done' EXIT

fail() { echo "test-image: $*" >&2; exit 1; }

# Reports the version of this checkout.
version="$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)"
found="$(docker run --rm "$image" --version)"
[[ "$found" == "spool $version" ]] || fail "got '$found', expected version $version"

# Serves a write and a read with a mounted config, and keeps the data on /data.
config="$(mktemp -d)"
cleanup+=("rm -rf $config")
cat > "$config/spool.yaml" <<YAML
data_dir: /data
bind: 0.0.0.0:8787
tokens:
  - name: admin
    token_env: SPOOL_ADMIN_TOKEN
    read: [""]
    write: [""]
YAML
chmod -R a+rX "$config"
volume="spool-image-test-$$"
cleanup+=("docker volume rm $volume")
container="$(docker run -d "${hardening[@]}" -e SPOOL_ADMIN_TOKEN=test-admin-token \
  -v "$config:/etc/spool:ro" -v "$volume:/data" -p 127.0.0.1::8787 "$image")"
cleanup=("docker rm -fv $container" "${cleanup[@]}")
port="$(docker port "$container" 8787/tcp | head -n1 | sed 's/.*://')"
base="http://127.0.0.1:$port"
auth=(-H "Authorization: Bearer test-admin-token")

for _ in $(seq 20); do
  curl -fs "$base/healthz" >/dev/null && break
  sleep 0.5
done
curl -fs "$base/healthz" >/dev/null || { docker logs "$container" >&2; fail "never became healthy"; }
curl -fs -X PUT "${auth[@]}" -H 'If-None-Match: *' --data 'hello' "$base/o/image-test/a.txt" >/dev/null \
  || { docker logs "$container" >&2; fail "PUT failed"; }
[[ "$(curl -fs "${auth[@]}" "$base/o/image-test/a.txt")" == "hello" ]] || fail "GET returned the wrong content"

# /spool is static and runs in a glibc image.
binary="$(mktemp -d)"
cleanup+=("rm -rf $binary")
id="$(docker create "$image")"
docker cp -q "$id:/spool" "$binary/spool"
docker rm "$id" >/dev/null
file "$binary/spool" | grep -Eq 'statically linked|static-pie linked' \
  || fail "not a static binary: $(file "$binary/spool")"
copied="spool-image-test-copied-$$"
cleanup+=("docker rmi -f $copied")
printf 'FROM %s AS spool\nFROM debian:bookworm-slim\nCOPY --from=spool /spool /usr/local/bin/spool\n' "$image" \
  | docker build -q -t "$copied" - >/dev/null
found="$(docker run --rm "$copied" spool --version)"
[[ "$found" == "spool $version" ]] || fail "copied binary got '$found'"

echo "spool: image test passed"
