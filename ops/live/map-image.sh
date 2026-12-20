#!/usr/bin/env bash
set -euo pipefail

[[ "$MAP_BASE" =~ ^ghcr.io/onenoted/sequoia-map-server@sha256:[0-9a-f]{64}$ ]]
echo "$GHCR_TOKEN" | docker login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
docker pull --quiet --platform linux/amd64 "$MAP_BASE" &
pull=$!
PATH="$PWD/.data/browser-bin:$PATH" xtask web --release map
backend_key="$(git ls-files -z -- Cargo.toml Cargo.lock shared server | LC_ALL=C sort -z |
  xargs -0 sha256sum | sha256sum | cut -c1-16)"
wait "$pull"
docker buildx build --platform linux/amd64 --file ops/live/Mapfile \
  --build-arg "SERVER=$MAP_BASE" --build-arg "SOURCE_COMMIT=$GITHUB_SHA" --build-arg "BACKEND_KEY=$backend_key" \
  --tag "$SERVER_IMAGE:sha-$GITHUB_SHA" --metadata-file "$RUNNER_TEMP/build.json" \
  --provenance=false --sbom=false --push client/dist
jq -er '."containerimage.digest" | select(test("^sha256:[0-9a-f]{64}$"))' "$RUNNER_TEMP/build.json" > server.digest
printf '%s\n' "$MAP_BASE" > map-base
