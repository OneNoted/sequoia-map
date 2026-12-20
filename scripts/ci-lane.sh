#!/usr/bin/env bash
set -euo pipefail

finish() {
  printf 'lane=%s\nchecked=%s\n' "$1" "${2:-false}" | tee -a "${GITHUB_OUTPUT:-/dev/null}"
  exit 0
}

case "${EVENT:-}" in
  local) base="$(git merge-base origin/main HEAD)" || finish full ;;
  pull_request) base="$(git rev-parse --verify --quiet HEAD^1)" || finish full ;;
  push|merge_group) base="${BEFORE:-}" ;;
  *) finish full ;;
esac
[[ "$base" =~ ^[0-9a-f]{40}$ && "$base" != 0000000000000000000000000000000000000000 ]] || finish full
if [[ "$EVENT" == push || "$EVENT" == merge_group ]] && ! git cat-file -e "$base^{commit}" 2>/dev/null; then
  git fetch --quiet --no-tags --depth=1 origin "$base" || finish full
fi

changes="$(mktemp)"
trap 'rm -f "$changes"' EXIT
if [[ "$EVENT" == local ]]; then
  git diff --name-only --no-renames -z "$base" > "$changes" || finish full
  git ls-files -z --others --exclude-standard >> "$changes" || finish full
  [[ -s "$changes" ]] || finish full
else
  git diff --name-only --no-renames -z "$base" HEAD > "$changes" || finish full
fi
lane=docs
while IFS= read -r -d '' path; do
  case "$path" in
    README.md|AGENTS.md|LICENSE|docs/*|ops/*|.ci/*|.cargo/audit.toml|\
    Dockerfile|.dockerignore|services/sequoia-ingest/Dockerfile|compose.yaml|\
    .github/workflows/deploy-images.yml|client/input.css|claims-client/input.css) ;;
    client/public/*) lane=full; break ;;
    client/*|claims-client/*|browser-map/*|wasm/*) lane=client ;;
    *) lane=full; break ;;
  esac
done < "$changes"

checked_pull_request() {
  local api="repos/$GITHUB_REPOSITORY" head pr tree
  head="$(git rev-parse HEAD)" || return 1
  [[ "$(git rev-parse HEAD^1)" == "$base" ]] || return 1
  pr="$(gh api "$api/commits/$head/pulls" --jq \
    "[.[] | select(.merged_at and .merge_commit_sha == \"$head\" and .base.ref == \"main\") | .head.sha] | if length == 1 then .[0] else empty end")" || return 1
  [[ "$pr" =~ ^[0-9a-f]{40}$ ]] || return 1
  tree="$(gh api "$api/git/commits/$pr" --jq '.tree.sha')" || return 1
  [[ "$tree" == "$(git rev-parse 'HEAD^{tree}')" ]] || return 1
  gh api "$api/actions/workflows/ci.yml/runs?event=pull_request&status=success&head_sha=$pr" \
    --jq "any(.workflow_runs[].pull_requests[]; .head.sha == \"$pr\" and .base.sha == \"$base\")" | grep -x true >/dev/null
}

if [[ "$EVENT" == push && "$lane" != docs && -n "${GITHUB_REPOSITORY:-}" ]] && checked_pull_request; then
  finish "$lane" true
fi
finish "$lane"
