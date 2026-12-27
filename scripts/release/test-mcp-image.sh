#!/bin/sh
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
cd "$root"

# Exercise the publication decisions without a Docker daemon or GitHub access.
cat > "$tmp/gh" <<'EOF'
#!/bin/sh
[ "$1" = api ] && [ "$2" = --paginate ] || exit 1
printf '%s\n' v1.2.10-beta.2 v1.2.9 v1.2.10-beta.10 v1.2.10
EOF
cat > "$tmp/docker" <<'EOF'
#!/bin/sh
set -eu
echo "$*" >> "$CALLS"
case "$1 $2" in
    'image load') test -f "$4" ;;
    'image inspect') echo "linux/${3##*-} $VERSION ${IMAGE_REVISION:-$(git rev-parse HEAD)}" ;;
    'buildx imagetools')
        if [ "$3" = inspect ]; then cat "$MANIFEST"; fi ;;
    'push '*|'tag '*) ;;
    *) exit 1 ;;
esac
EOF
chmod +x "$tmp/gh" "$tmp/docker"
export PATH="$tmp:$PATH" GITHUB_REPOSITORY=local/fixture
export CALLS="$tmp/calls" MANIFEST="$tmp/manifest"
image=registry.invalid/test
publish() {
    : > "$CALLS"
    VERSION=$1 bash scripts/release/publish-mcp-image.sh "$tmp" "$image" "$1" "$2" >/dev/null
}

touch "$tmp/lazydb-mcp-amd64.tar"
if publish 1.2.10 stable; then echo 'accepted a missing image' >&2; exit 1; fi
if grep -q '^push ' "$CALLS"; then echo 'pushed a partial release' >&2; exit 1; fi
touch "$tmp/lazydb-mcp-arm64.tar"
echo '{"manifests":[{"platform":{"os":"linux","architecture":"arm64"}},{"platform":{"os":"linux","architecture":"amd64"}}]}' > "$MANIFEST"

if (export IMAGE_REVISION=wrong; publish 1.2.10 stable) 2>/dev/null; then echo 'accepted a mismatched revision' >&2; exit 1; fi
if grep -q '^push ' "$CALLS"; then echo 'pushed a mismatched image' >&2; exit 1; fi
if publish 1.2.11 stable 2>/dev/null; then echo 'accepted an unpublished version' >&2; exit 1; fi
if grep -q '^push ' "$CALLS"; then echo 'pushed an unpublished version' >&2; exit 1; fi

publish 1.2.10 stable
grep -Fxq "buildx imagetools create -t $image:1.2.10 -t $image:v1.2.10 $image:1.2.10-amd64 $image:1.2.10-arm64" "$CALLS"
grep -Fxq "buildx imagetools create -t $image:latest $image:1.2.10" "$CALLS"
publish 1.2.10-beta.10 beta
grep -Fxq "buildx imagetools create -t $image:beta $image:1.2.10-beta.10" "$CALLS"
if grep -q ':latest' "$CALLS"; then echo 'beta overwrote latest' >&2; exit 1; fi
for channel in stable beta; do
    case "$channel" in stable) version=1.2.9 ;; beta) version=1.2.10-beta.2 ;; esac
    publish "$version" "$channel"
    grep -Fq "create -t $image:$version " "$CALLS"
    if grep -Eq ':(latest|beta) ' "$CALLS"; then echo 'older release moved a channel' >&2; exit 1; fi
done
echo '{"manifests":[{"platform":{"os":"linux","architecture":"amd64"}}]}' > "$MANIFEST"
if publish 1.2.10 stable; then echo 'accepted an incomplete index' >&2; exit 1; fi
if grep -q ':latest' "$CALLS"; then echo 'promoted an incomplete index' >&2; exit 1; fi
echo 'MCP image publication tests: ok'
