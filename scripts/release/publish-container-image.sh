#!/usr/bin/env bash
set -euo pipefail

dir=${1:?image directory required}
version=${2:?version required}
channel=${3:?channel required}
ghcr=${4:?GHCR image required}
hub=${5:?Docker Hub image required}
revision=$(git rev-parse HEAD)
case "$channel" in
    stable) alias=latest; suffix='' ;;
    beta)   alias=beta; suffix='-beta\.[1-9][0-9]*' ;;
    *) echo "Unknown channel: $channel" >&2; exit 1 ;;
esac

# Runs under the workflow's per-channel lock. An older rerun can repair its
# version tags, but must never move the channel past a newer published release.
gh api --paginate "repos/$GITHUB_REPOSITORY/releases?per_page=100" \
    --jq '.[] | select(.draft == false) | .tag_name' |
    grep -E "^v[0-9]+\\.[0-9]+\\.[0-9]+${suffix}$" | sort -V > "$dir/channel-tags"
grep -Fxq "v$version" "$dir/channel-tags" || {
    echo "Missing published $channel release v$version" >&2
    exit 1
}

# Validate both incoming artifacts before pushing either platform.
for arch in amd64 arm64; do
    docker image load --input "$dir/lazydb-$arch.tar"
    metadata=$(docker image inspect "lazydb:$version-$arch" --format \
        '{{.Os}}/{{.Architecture}} {{index .Config.Labels "org.opencontainers.image.version"}} {{index .Config.Labels "org.opencontainers.image.revision"}}')
    [[ "$metadata" == "linux/$arch $version $revision" ]] || {
        echo "Incorrect platform, version or revision for $arch" >&2
        exit 1
    }
done

publish_version() {
    local image=$1 index=$2 arch
    for arch in amd64 arm64; do
        docker tag "lazydb:$version-$arch" "$image:$version-$arch"
        docker push "$image:$version-$arch"
    done

    docker buildx imagetools create -t "$image:$version" -t "$image:v$version" \
        "$image:$version-amd64" "$image:$version-arm64"
    docker buildx imagetools inspect --raw "$image:$version" > "$index"
    jq -e '[.manifests[].platform | .os + "/" + .architecture] | sort == ["linux/amd64","linux/arm64"]' "$index"
    docker buildx imagetools inspect --raw "$image:v$version" | cmp - "$index"
    docker buildx imagetools inspect "$image:$version"
}

promote_channel() {
    local image=$1 index=$2
    docker buildx imagetools create -t "$image:$alias" "$image:$version"
    docker buildx imagetools inspect --raw "$image:$alias" | cmp - "$index"
}

# Reuse the same loaded images. Verify both registries' version tags before
# moving either channel, comparing each alias against its own registry's index.
publish_version "$ghcr" "$dir/ghcr.json"
publish_version "$hub" "$dir/dockerhub.json"
if [[ "$(tail -n 1 "$dir/channel-tags")" == "v$version" ]]; then
    promote_channel "$ghcr" "$dir/ghcr.json"
    promote_channel "$hub" "$dir/dockerhub.json"
else
    echo "Leaving $alias on the newer $channel release in both registries."
fi
