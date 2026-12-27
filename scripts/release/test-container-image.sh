#!/bin/sh
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
cd "$root"

# Exercise publication without a Docker daemon, registries or GitHub access.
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
        if [ "$3" = inspect ]; then
            ref=${5:-$4}
            case "$ref" in
                "$GHCR_IMAGE":*) cat "$GHCR_MANIFEST" ;;
                "$DOCKERHUB_IMAGE":*) cat "$DOCKERHUB_MANIFEST" ;;
                *) exit 1 ;;
            esac
            if [ "$ref" = "${MISMATCH:-}" ]; then echo; fi
        fi ;;
    'push '*) test "$2" != "${FAIL_PUSH:-}" ;;
    'tag '*) ;;
    *) exit 1 ;;
esac
EOF
chmod +x "$tmp/gh" "$tmp/docker"
export PATH="$tmp:$PATH" GITHUB_REPOSITORY=local/fixture
export CALLS="$tmp/calls" GHCR_MANIFEST="$tmp/mock-ghcr.json" DOCKERHUB_MANIFEST="$tmp/mock-hub.json"
export GHCR_IMAGE=ghcr.invalid/test DOCKERHUB_IMAGE=hub.invalid/test
publish() {
    : > "$CALLS"
    VERSION=$1 bash scripts/release/publish-container-image.sh "$tmp" "$1" "$2" "$GHCR_IMAGE" "$DOCKERHUB_IMAGE" >/dev/null
}

check_version() {
    test "$(grep -c '^image load ' "$CALLS")" = 2
    test "$(grep -c '^push ' "$CALLS")" = 4
    for arch in amd64 arm64; do
        grep -Fxq "image load --input $tmp/lazydb-$arch.tar" "$CALLS"
    done
    # Both registries must be verified before the first channel update.
    sed -E '/^buildx imagetools create .*:(latest|beta) /,$d' "$CALLS" > "$tmp/before-promotion"
    for image in "$GHCR_IMAGE" "$DOCKERHUB_IMAGE"; do
        for arch in amd64 arm64; do
            grep -Fxq "tag lazydb:$1-$arch $image:$1-$arch" "$tmp/before-promotion"
            grep -Fxq "push $image:$1-$arch" "$tmp/before-promotion"
        done
        grep -Fxq "buildx imagetools create -t $image:$1 -t $image:v$1 $image:$1-amd64 $image:$1-arm64" "$tmp/before-promotion"
        for tag in "$1" "v$1"; do
            grep -Fxq "buildx imagetools inspect --raw $image:$tag" "$tmp/before-promotion"
        done
    done
}

check_no_promotion() {
    if grep -Eq ':(latest|beta)( |$)' "$CALLS"; then echo 'unexpected channel update' >&2; exit 1; fi
}

touch "$tmp/lazydb-amd64.tar"
if publish 1.2.10 stable; then echo 'accepted a missing image' >&2; exit 1; fi
if grep -q '^push ' "$CALLS"; then echo 'pushed a partial release' >&2; exit 1; fi
touch "$tmp/lazydb-arm64.tar"
echo '{"manifests":[{"platform":{"os":"linux","architecture":"arm64"}},{"platform":{"os":"linux","architecture":"amd64"}}]}' > "$GHCR_MANIFEST"
# Each registry may serialize its own index differently.
jq '.manifests |= reverse' "$GHCR_MANIFEST" > "$DOCKERHUB_MANIFEST"

if (export IMAGE_REVISION=wrong; publish 1.2.10 stable) 2>/dev/null; then echo 'accepted a mismatched revision' >&2; exit 1; fi
if grep -q '^push ' "$CALLS"; then echo 'pushed a mismatched image' >&2; exit 1; fi
if publish 1.2.11 stable 2>/dev/null; then echo 'accepted an unpublished version' >&2; exit 1; fi
if grep -q '^push ' "$CALLS"; then echo 'pushed an unpublished version' >&2; exit 1; fi

for channel in stable beta; do
    case "$channel" in
        stable) version=1.2.10; alias=latest; other=beta ;;
        beta) version=1.2.10-beta.10; alias=beta; other=latest ;;
    esac
    publish "$version" "$channel"
    check_version "$version"
    for image in "$GHCR_IMAGE" "$DOCKERHUB_IMAGE"; do
        grep -Fxq "buildx imagetools create -t $image:$alias $image:$version" "$CALLS"
        grep -Fxq "buildx imagetools inspect --raw $image:$alias" "$CALLS"
    done
    if grep -q ":$other" "$CALLS"; then echo "$channel overwrote $other" >&2; exit 1; fi

    case "$channel" in stable) version=1.2.9 ;; beta) version=1.2.10-beta.2 ;; esac
    publish "$version" "$channel"
    check_version "$version"
    check_no_promotion
done
if (export FAIL_PUSH="$DOCKERHUB_IMAGE:1.2.10-arm64"; publish 1.2.10 stable); then echo 'ignored Docker Hub push failure' >&2; exit 1; fi
grep -Fxq "push $DOCKERHUB_IMAGE:1.2.10-arm64" "$CALLS"
check_no_promotion
if (export MISMATCH="$DOCKERHUB_IMAGE:v1.2.10"; publish 1.2.10 stable) 2>/dev/null; then echo 'accepted mismatched Docker Hub tags' >&2; exit 1; fi
grep -Fxq "buildx imagetools inspect --raw $DOCKERHUB_IMAGE:v1.2.10" "$CALLS"
check_no_promotion
echo '{"manifests":[{"platform":{"os":"linux","architecture":"amd64"}}]}' > "$DOCKERHUB_MANIFEST"
if publish 1.2.10 stable; then echo 'accepted an incomplete index' >&2; exit 1; fi
check_no_promotion
echo 'Container image publication tests: ok'
