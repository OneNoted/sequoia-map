#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
route=/data/coolify/proxy/dynamic/map-live.yaml
url=https://map.seqwawa.com
proxy=(curl --http2 --resolve map.seqwawa.com:443:127.0.0.1 --max-time 3 -fsS)
confirm() {
    local headers
    for _ in {1..30}; do
        if headers="$("${proxy[@]}" "$@" -D - -o /dev/null "$url/api/territories")" &&
           grep -iq '^x-map-router: live' <<<"$headers" &&
           "${proxy[@]}" "$@" -o /dev/null "$url/iris/health" &&
           "${proxy[@]}" "$@" -o /dev/null "$url/"; then
            return 0
        fi
        sleep 1
    done
    return 1
}

undo() {
    test -f "$route"
    if ! python3 deploy.py restore "$route"; then
        systemctl enable --now map-release.timer
        return 1
    fi
    systemctl disable --now map-release.timer
}

if [[ "${1:-}" == undo ]]; then
    undo
    exit 0
fi
test ! -e "$route"
test ! -e current.json
test -s bootstrap.json
install -m 644 map-release.service map-release.timer /etc/systemd/system/
systemctl daemon-reload
trap 'rm -f "$route" "$route.tmp"' EXIT
sed "/rule: Host/s/$/ \\&\\& Header(\`X-Map-Probe\`, \`staging\`)/" route.yaml >"$route.tmp"
chmod 644 "$route.tmp"
mv "$route.tmp" "$route"
confirm -H 'X-Map-Probe: staging'
python3 deploy.py seed
install -m 644 route.yaml "$route.tmp"
mv "$route.tmp" "$route"
confirm
trap undo EXIT
printf '%s' "$route" >state/server/staging
python3 deploy.py adopt
confirm
systemctl enable --now map-release.timer
trap - EXIT
