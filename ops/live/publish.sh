#!/usr/bin/env bash
set -euo pipefail
docker buildx build --platform linux/amd64 --provenance=false --sbom=false --push \
    --tag "${1}:live" --label "io.sequoia.release=$(cat "$2")" \
    --label "io.sequoia.bundle=$(cat "$3")" --file - . <<'DOCKER'
FROM scratch
COPY compose.yaml /compose.yaml
DOCKER
