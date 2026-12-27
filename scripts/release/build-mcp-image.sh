#!/usr/bin/env bash
set -euo pipefail

# Run on the matching native Linux runner after smoke-linux-runtime.sh has
# validated the archive and its runtime report. This job has no registry token.
archive=${1:?release archive required}
version=${2:?version required}
target=${3:?target required}
output=${4:?output directory required}
case "$target" in
  x86_64-unknown-linux-gnu) arch=amd64 ;;
  aarch64-unknown-linux-gnu) arch=arm64 ;;
  *) echo "Unsupported MCP image target: $target" >&2; exit 1 ;;
esac
image="lazydb-mcp:$version-$arch"
tmp=$(mktemp -d)
container=
cleanup() {
    if [[ -n "$container" ]]; then docker rm -f "$container" >/dev/null || true; fi
    rm -rf "$tmp"
}
trap cleanup EXIT

mkdir -p "$tmp/usr/local/bin"
tar -xJf "$archive" -C "$tmp/usr/local/bin" --strip-components=1 "lazydb_${version}_${target}/lazydb"
chmod 0755 "$tmp/usr/local/bin/lazydb"
revision=$(git rev-parse HEAD)
docker buildx build --platform "linux/$arch" --load --provenance=false \
    --build-context "builder=$tmp" --tag "$image" \
    --label "org.opencontainers.image.version=$version" \
    --label "org.opencontainers.image.revision=$revision" .

# No external database or real credentials are needed to exercise the HTTP router.
container=$(docker run -d --pull never --platform "linux/$arch" --network none --read-only \
    -e LAZYDB_DB_URL=postgresql://reader@db.invalid/test \
    -e LAZYDB_DB_PASSWORD=smoke -e LAZYDB_MCP_TOKEN=smoke "$image")
docker cp "$container:/usr/local/bin/lazydb" "$tmp/installed"
cmp "$tmp/usr/local/bin/lazydb" "$tmp/installed"
docker exec "$container" curl -fsS --retry 5 --retry-connrefused http://127.0.0.1:8080/healthz
status=$(docker exec "$container" curl -sS -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:8080/mcp)
[[ "$status" == 401 ]] || { echo "Expected HTTP 401, got $status" >&2; exit 1; }
docker exec "$container" curl -fsS http://127.0.0.1:8080/mcp \
    -H 'Authorization: Bearer smoke' -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-06-18' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' |
    jq -e '[.result.tools[].name] | sort == ["describe_object","get_context","get_relationships","list_connections","query","search_schema"]'
docker image save --output "$output/lazydb-mcp-$arch.tar" "$image"
