#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
root=$(mktemp -d)
trap 'rmdir "$root"' EXIT
tests=$(cargo test --locked -p sequoia-server --bin sequoia-server --no-run --message-format=json |
  jq -r 'select(.reason == "compiler-artifact" and .profile.test and .target.name == "sequoia-server") | .executable')
tmpdir=$(sed -n 's/^ENV TMPDIR=//p' Dockerfile)

bwrap --die-with-parent --ro-bind /usr /usr --ro-bind /lib /lib --ro-bind-try /lib64 /lib64 --ro-bind /etc /etc --proc /proc --dev /dev \
  --ro-bind "$tests" /tests --dir /home/sequoia --dir /tmp --dir "$PWD" --remount-ro / --bind "$root" /tmp \
  --ro-bind "$PWD" "$PWD" \
  --setenv HOME /home/sequoia --setenv TMPDIR "$tmpdir" \
  /tests --exact \
  history::captures::tests::a_late_capture_in_a_sealed_second_keeps_existing_cursors_and_recomputes_holds \
  routes::map_image::tests::png_export_has_the_requested_width \
  routes::map_image::tests::webp_export_carries_snapshot_metadata_and_revalidates |
  awk '{print} /^test result: ok. 3 passed;/ {passed=1} END {exit !passed}'
