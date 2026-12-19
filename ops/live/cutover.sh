#!/usr/bin/env bash
set -euo pipefail
cd /opt/sequoia-map
route=/data/coolify/proxy/dynamic/map-live.yaml
install -m 644 route.yaml "$route.tmp"
mv "$route.tmp" "$route"
for _ in {1..30}; do
    if curl --resolve map.seqwawa.com:443:127.0.0.1 --max-time 3 -fsS -D - -o /dev/null https://map.seqwawa.com/api/territories | grep -iq '^x-map-router: live'; then
        python3 deploy.py adopt
        install -m 644 map-release.service map-release.timer /etc/systemd/system/
        systemctl daemon-reload
        systemctl enable --now map-release.timer
        exit 0
    fi
    sleep 1
done
rm "$route"
echo "The new route was not confirmed. Kept the original containers." >&2
exit 1
