#!/usr/bin/env bash
set -euo pipefail
release="$(jq -cn --arg commit "$3" --arg api "$2" --argjson images "$4" \
    --rawfile compose compose.yaml '{commit:$commit,api:$api,images:$images,compose:$compose}')"
docker buildx build --platform linux/amd64 --provenance=false --sbom=false --push \
    --tag "${1}:live" --label "io.sequoia.release=${release}" --file - . <<'DOCKER'
FROM scratch
COPY compose.yaml /compose.yaml
DOCKER
