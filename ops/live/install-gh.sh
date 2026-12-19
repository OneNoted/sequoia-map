#!/usr/bin/env bash
set -euo pipefail
umask 077
version=2.104.0
sha256=98cb101ad87dbbd3f6b2f2bfcbd43197ccd07643140121d8a9cfaa91eadbc24e
archive="gh_${version}_linux_amd64"
tmp="$(mktemp -d .gh.XXXXXXXX)"
trap 'rm -rf "$tmp"' EXIT
curl --proto '=https' -fsSL --retry 3 "https://github.com/cli/cli/releases/download/v$version/$archive.tar.gz" -o "$tmp/gh.tar.gz"
printf '%s  %s\n' "$sha256" "$tmp/gh.tar.gz" | sha256sum --check
tar -xzf "$tmp/gh.tar.gz" -C "$tmp" "$archive/bin/gh"
install -m 700 "$tmp/$archive/bin/gh" "$tmp/gh"
"$tmp/gh" attestation verify --help | grep -- --source-digest >/dev/null
mv "$tmp/gh" ./gh
