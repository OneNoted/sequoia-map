#!/usr/bin/env bash
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/ci-lane.sh"
repo="$(mktemp -d)"
trap 'rm -rf "$repo"' EXIT
cd "$repo"
git init -q -b main
git config user.name ci
git config user.email ci@example.invalid
export GITHUB_OUTPUT=/dev/null GITHUB_REPOSITORY=o/r

save() {
  git add -A
  git -c commit.gpgsign=false commit -qm "$1"
}

expect() {
  local actual
  actual="$(EVENT="$1" BEFORE="${3:-}" bash "$script")"
  if [[ "$actual" != "lane=$2"$'\n'"checked=${4:-false}" ]]; then
    echo "$1 $(git log -1 --format=%s): wanted $2 checked=${4:-false}, got $actual" >&2
    exit 1
  fi
}

gh() {
  local fixture
  case "$2" in
    */pulls) fixture='[{merged_at:"today",merge_commit_sha:env.LANDED,head:{sha:env.PR},base:{ref:"main"}}]' ;;
    */git/commits/*) fixture='{tree:{sha:env.TREE}}' ;;
    */runs\?*) fixture='{workflow_runs:[{pull_requests:[{head:{sha:env.PR},base:{sha:env.TESTED}}]}]}' ;;
    *) return 1 ;;
  esac
  jq -nr "$fixture | $4"
}
export -f gh

mkdir -p client/src claims-client/src browser-map/src wasm/src server/src docs
echo server > server/src/main.rs
save base
expect pull_request full
base="$(git rev-parse HEAD)"
git update-ref refs/remotes/origin/main "$base"
touch browser-map/src/new.rs
expect local client
echo changed >> server/src/main.rs
expect local full
git restore server/src/main.rs
rm browser-map/src/new.rs

touch docs/guide.md client/input.css claims-client/input.css
save styles
expect pull_request docs
expect workflow_dispatch full
expect merge_group full 0000000000000000000000000000000000000000

for crate in client claims-client browser-map wasm; do
  echo "$crate" > "$crate/src/lib.rs"
  save "$crate"
  expect pull_request client
done
expect merge_group client "$base"

export LANDED PR TREE TESTED
LANDED="$(git rev-parse HEAD)"
TREE="$(git rev-parse 'HEAD^{tree}')"
before="$(git rev-parse HEAD^1)"
PR="$(git -c commit.gpgsign=false commit-tree "$TREE" -p "$before" -m pr)"
TESTED="$before"
expect push client "$before" true
TESTED="$base" expect push client "$before"
TREE="$base" expect push client "$before"

git mv server/src/main.rs client/src/old.rs
save rename
expect pull_request full
git mv client/src/old.rs docs/old.md
save move
expect pull_request client
mkdir -p client/public shared/src
touch client/public/tile.webp
save assets
expect pull_request full
touch shared/src/lib.rs client/src/new.rs
save mixed
expect pull_request full
touch unknown
save unknown
expect pull_request full
echo 'CI lanes passed'
