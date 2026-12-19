#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$(dirname "$0")"
gh attestation verify --help | grep -- --source-digest >/dev/null
docker buildx version
project="$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project"}}' edge-sequoia-map)"
test -n "$project"
docker network inspect "$project" >/dev/null
docker volume inspect "${project}_client-releases" "${project}_ingest-data" >/dev/null
install -m 600 "/data/coolify/applications/$project/.env" .env
printf '{"project":"%s","network":"%s","prefix":"map-live","legacy":{"server":"server-sequoia-map","ingest":"ingest-sequoia-map","edge":"edge-sequoia-map"}}\n' "$project" "$project" >config.json
python3 deploy.py prepare
