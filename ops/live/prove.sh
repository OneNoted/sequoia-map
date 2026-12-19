#!/usr/bin/env bash
set -euo pipefail
test "$(id -u)" = 0
test -x ./router
dir="$(cd "$(dirname "$0")" && pwd)"
bash "$dir/install-gh.sh"
for kind in server ingest edge; do
    docker image inspect "map-proof-$kind:1" >/dev/null
done
if docker ps -a --format '{{.Names}}' | grep -E '^(map-proof-|proof-live-)' || docker volume ls --format '{{.Name}}' | grep '^map-proof_'; then
    echo "map-proof is already in use" >&2
    exit 1
fi
docker network create --internal map-proof-net
cleanup() {
    if [ "$?" != 0 ]; then
        docker ps -a --format "{{.Names}}" | grep -E "^(map-proof-proxy|proof-live-|map-proof-server-1|map-proof-ingest-1)" | while read -r name; do echo "$name"; docker logs --tail 8 "$name" 2>&1 | cut -c1-210; done || true
    fi
    docker ps -a --format '{{.Names}}' | grep -E '^(map-proof-|proof-live-)' | xargs -r docker rm -fv || true
    docker volume ls --format '{{.Name}}' | grep '^map-proof_' | xargs -r docker volume rm || true
    docker network rm map-proof-net
    docker image ls --format '{{.Repository}}:{{.Tag}}' | grep "^$registry/" | grep -v '<none>' | xargs -r docker image rm || true
    docker image ls --digests --format '{{.Repository}}@{{.Digest}}' | grep "^$registry/" | xargs -r docker image rm || true
}
registry=unused
trap cleanup EXIT
docker run -d --name map-proof-registry -p 127.0.0.1::5000 registry:2
registry="$(docker port map-proof-registry 5000/tcp)"
docker run -d --name map-proof-feed --network map-proof-net -v "$dir/feed.py:/feed.py:ro" python:3.13-alpine python /feed.py
cat >config.json <<JSON
{"project":"map-proof","network":"map-proof-net","prefix":"proof-live","source":"$registry/server:live","legacy":{"server":"map-proof-server-1","ingest":"map-proof-ingest-1","edge":"map-proof-edge-1"}}
JSON
cat >.env <<'CONFIG'
POSTGRES_PASSWORD=stack-test-only
INTERNAL_INGEST_TOKEN=test-only-synthetic-stack-123456789
TERRITORY_POLL_INTERVAL_SECS=1
WYNNCRAFT_TERRITORY_URL=http://map-proof-feed:16789/
SEQUOIA_BACKEND_BASE_URL=http://map-proof-feed:16789
MAP_DOMAIN=http://localhost
SEQUOIA_SERVER_IMAGE=ghcr.io/onenoted/sequoia-map-server@sha256:7bce9e122a0170c46d807d6b70c3ed4c8338766a0ea23895943e4b7a25bf4504
SEQUOIA_INGEST_IMAGE=ghcr.io/onenoted/sequoia-map-ingest@sha256:bd3dcdf7df4e14f77b6d574a7fb4dca5577fe9889d3fb83f1039fa668f4d79bb
SEQUOIA_EDGE_IMAGE=ghcr.io/onenoted/sequoia-map-edge@sha256:96a1ed8d6c02e741eec84496c4dc3c2ed349fb00aae75b00254571b542817bf4
CONFIG
echo '{"networks":{"default":{"external":true,"name":"map-proof-net"}},"services":{"server":{"command":["sh","-c","if test -f /tmp/slow; then sleep 5; fi; exec /app/sequoia-server"]}}}' >network.json
sed '/^      SEQUOIA_INGEST_BIND:/i\      INGEST_REQUIRE_SESSION_PROOF: "false"' "$dir/../../compose.yaml" >compose.yaml
docker compose -p map-proof --env-file .env -f compose.yaml -f network.json up --pull never --wait --wait-timeout 90
docker build -q -t "$registry/server:2" - <<'IMAGE'
FROM map-proof-server:1
USER root
RUN printf '123456789abcdef0\n' > /app/backend-key
USER sequoia
IMAGE
docker build -q -t "$registry/ingest:2" - <<'IMAGE'
FROM map-proof-ingest:1
ENV RUST_BACKTRACE=1
IMAGE
docker build -q -t "$registry/edge:2" - <<'IMAGE'
FROM map-proof-edge:1
RUN sed -i '/X-Frame-Options/a\        X-Probe "updated"' /etc/caddy/Caddyfile
IMAGE
docker build -q -t "$registry/edge:bad" - <<'IMAGE'
FROM map-proof-edge:1
RUN sed -i 's/respond @metrics 403/respond @metrics 503/' /etc/caddy/Caddyfile
IMAGE
docker build -q -t "$registry/server:3" - <<IMAGE
FROM map-proof-server:1
RUN sed -i 's|</title>| updated</title>|' /app/client/dist/index.html
IMAGE
for kind in server ingest edge; do
    docker tag "map-proof-$kind:1" "$registry/$kind:1"
done
for tag in server:1 server:2 server:3 ingest:1 ingest:2 edge:1 edge:2 edge:bad; do
    docker push -q "$registry/$tag"
done
mkdir dynamic
docker run -d --name map-proof-proxy --network map-proof-net -v "$PWD/dynamic:/dynamic:ro" traefik:v3.7.16 \
    --entrypoints.https.address=:8443 --entrypoints.http.address=:8080 --providers.file.directory=/dynamic --providers.providersThrottleDuration=100ms
ip="$(docker inspect -f '{{(index .NetworkSettings.Networks "map-proof-net").IPAddress}}' map-proof-proxy)"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 \
    -subj '/CN=map.seqwawa.com' -addext "subjectAltName=DNS:map.seqwawa.com,IP:$ip" \
    -keyout dynamic/test.key -out dynamic/test.crt
cat >dynamic/legacy.yaml <<'YAML'
tls:
  stores:
    default:
      defaultCertificate:
        certFile: /dynamic/test.crt
        keyFile: /dynamic/test.key
http:
  routers:
    original:
      rule: PathPrefix(`/`)
      priority: 1
      entryPoints: [https]
      service: original
      tls: {}
  services:
    original:
      loadBalancer:
        servers:
          - url: http://map-proof-edge-1:80
YAML
sed -e 's/map-live-router/proof-live-router/g' -e 's/^      tls:$/      tls: {}/' -e '/certResolver:/d' "$dir/route.yaml" >route.yaml
sed -e "s|/data/coolify/proxy/dynamic|$PWD/dynamic|" \
    -e "s|--resolve map.seqwawa.com:443:127.0.0.1|--cacert dynamic/test.crt --connect-to map.seqwawa.com:443:$ip:8443|" \
    -e 's|systemctl |./systemctl |g' -e '/install .*map-release.service/d' \
    -e "s|python3 deploy.py|$1 -B $dir/probe.py|" "$dir/cutover.sh" >cutover.sh
cat >systemctl <<'TIMER'
#!/usr/bin/env bash
set -eu
case "$1" in
    daemon-reload) ;;
    enable) touch timer ;;
    disable) test ! -f dynamic/map-live.yaml && test ! -f current.json; rm -f timer ;;
    *) exit 1 ;;
esac
TIMER
chmod 700 systemctl
"$1" -B "$dir/probe.py"
