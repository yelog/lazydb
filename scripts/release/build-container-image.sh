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
  *) echo "Unsupported container image target: $target" >&2; exit 1 ;;
esac
image="lazydb:$version-$arch"
tmp=$(mktemp -d)
container=
cleanup() {
    if [[ -n "$container" ]]; then docker rm -f "$container" >/dev/null || true; fi
    rm -rf "$tmp"
}
trap cleanup EXIT

mkdir -p "$tmp/usr/local/bin" "$output"
tar -xJf "$archive" -C "$tmp/usr/local/bin" --strip-components=1 "lazydb_${version}_${target}/lazydb"
chmod 0755 "$tmp/usr/local/bin/lazydb"
revision=$(git rev-parse HEAD)
docker buildx build --platform "linux/$arch" --load --provenance=false \
    --build-context "builder=$tmp" --tag "$image" \
    --label "org.opencontainers.image.version=$version" \
    --label "org.opencontainers.image.revision=$revision" .

run_args=(--pull never --platform "linux/$arch" --network none --read-only)
docker image inspect "$image" --format '{{json .Config}}' |
    jq -e '.Entrypoint == ["lazydb"] and .Cmd == ["--help"] and .Healthcheck == null'
docker run --rm "${run_args[@]}" "$image" > "$tmp/help"
grep -q '^Usage: lazydb ' "$tmp/help"
docker run --rm "${run_args[@]}" "$image" version --json |
    jq -e --arg version "$version" '.version == $version'

# MCP is opt-in. Exercise the Compose command offline with fixture credentials.
container=$(docker run -d "${run_args[@]}" \
    -e LAZYDB_DB_URL=postgresql://reader@db.invalid/test \
    -e LAZYDB_DB_PASSWORD=smoke -e LAZYDB_MCP_TOKEN=smoke \
    "$image" mcp serve --transport http --listen 0.0.0.0:8080)
docker cp "$container:/usr/local/bin/lazydb" "$tmp/installed"
cmp "$tmp/usr/local/bin/lazydb" "$tmp/installed"
docker exec "$container" curl -fsS --retry 5 --retry-connrefused -o /dev/null http://127.0.0.1:8080/healthz
status=$(docker exec "$container" curl -sS -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:8080/mcp)
[[ "$status" == 401 ]] || { echo "Expected HTTP 401, got $status" >&2; exit 1; }
docker exec "$container" curl -fsS http://127.0.0.1:8080/mcp \
    -H 'Authorization: Bearer smoke' -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-06-18' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' |
    jq -e '[.result.tools[].name] | sort == ["describe_object","get_context","get_relationships","list_connections","query","search_schema"]'
docker image save --output "$output/lazydb-$arch.tar" "$image"
