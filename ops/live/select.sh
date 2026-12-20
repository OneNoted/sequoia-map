#!/usr/bin/env bash
set -euo pipefail

api="repos/$GITHUB_REPOSITORY"
tree="$(git rev-parse 'HEAD^{tree}')"
all='["server","ingest","edge"]'
images='{}'
selected="$all"

baseline() {
  local runs run sha conclusion published
  runs="$(gh api "$api/actions/workflows/deploy-images.yml/runs?branch=main&per_page=20" \
    --jq '.workflow_runs[] | [.id, .head_sha, (.conclusion // "pending")] | @tsv')" || return 1
  while IFS=$'\t' read -r run sha conclusion; do
    [[ "$run" == "$GITHUB_RUN_ID" ]] && continue
    [[ "$run" =~ ^[0-9]+$ && "$sha" =~ ^[0-9a-f]{40}$ && "$conclusion" == success ]] || return 1
    published="$(gh api "$api/actions/runs/$run/jobs?filter=latest&per_page=100" \
      --jq 'if .total_count != (.jobs | length) then error("Incomplete jobs") else any(.jobs[]; .name == "Publish Live Release" and .conclusion == "success") end')" || return 1
    [[ "$published" == false ]] && continue
    [[ "$published" == true ]] || return 1
    gh run download "$run" --name live-release --dir "$RUNNER_TEMP/baseline" || return 1
    jq -ce --arg sha "$sha" 'select(.commit == $sha) | .images | select(keys == ["edge","ingest","server"])' \
      "$RUNNER_TEMP/baseline/release.json" || return 1
    return 0
  done <<< "$runs"
  return 1
}

candidate() {
  local pr head run path kind digest refs='{}'
  pr="$(gh api "$api/commits/$GITHUB_SHA/pulls" --jq \
    "[.[] | select(.merged_at and .merge_commit_sha == \"$GITHUB_SHA\" and .base.ref == \"main\" and .user.login == \"OneNoted\" and .head.repo.full_name == \"$GITHUB_REPOSITORY\")] | if length == 1 then .[0] else empty end")" || return 1
  head="$(jq -er .head.sha <<< "$pr")" || return 1
  [[ "$head" =~ ^[0-9a-f]{40}$ ]] || return 1
  run="$(gh api "$api/actions/workflows/ci.yml/runs?event=pull_request&status=success&head_sha=$head" --jq \
    "[.workflow_runs[] | select(.head_repository.full_name == \"$GITHUB_REPOSITORY\" and .head_sha == \"$head\")] | .[0].id // empty")" || return 1
  [[ "$run" =~ ^[0-9]+$ ]] || return 1
  path="$RUNNER_TEMP/candidate"
  for kind in $(jq -r '.[]' <<< "$selected"); do
    gh run download "$run" --name "digest-$tree-$kind" --dir "$path" || return 1
    digest="$(cat "$path/$kind.digest")" || return 1
    [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || return 1
    refs="$(jq -c --arg kind "$kind" --arg digest "$digest" '.[$kind]=$digest' <<< "$refs")" || return 1
  done
  echo "Reusing checked images from CI run $run for tree $tree." >&2
  echo "$refs"
}

map_only() {
  git merge-base --is-ancestor "$1" HEAD &&
    ! git diff --quiet "$1" HEAD -- client/src client/index.html client/input.css &&
    git diff --quiet "$1" HEAD -- . ':!client/src' ':!client/index.html' ':!client/input.css' \
      ':!docs' ':!README.md' ':!AGENTS.md' ':!.github/workflows/ci.yml'
}

release="$RUNNER_TEMP/baseline/release.json"
if [[ "$GITHUB_EVENT_NAME" == pull_request ]]; then
  base="$PR_BASE"
  if map_only "$base" && baseline >/dev/null && map_only "$(jq -er .commit "$release")"; then
    {
      echo "tree=$tree"
      echo 'matrix=["server"]'
      echo 'map_only=true'
      echo "map_base=$(jq -er '.map_base // .images.server' "$release")"
    } >> "$GITHUB_OUTPUT"
    exit 0
  fi
elif [[ "$GITHUB_EVENT_NAME" != workflow_dispatch ]] && previous="$(baseline)"; then
  base="$(jq -er .commit "$release")"
  images="$previous"
fi

if [[ "${1:-}" == map ]]; then
  map_only "${base:?No published baseline available}"
  selected='["server"]'
  for delay in 0 2 4 8; do
    if ((delay)); then sleep "$delay"; fi
    if prebuilt="$(candidate)"; then break; fi
  done
  [[ -n "$prebuilt" ]]
else
  cargo build --locked --manifest-path tools/xtask/Cargo.toml --no-default-features \
    --config 'profile.dev.package."*".opt-level=0'
  selector=tools/xtask/target/debug/xtask
  key="$("$selector" release key --commit HEAD)"
  echo "backend_key=$key" >> "$GITHUB_OUTPUT"
  if [[ -n "${base:-}" ]] && git merge-base --is-ancestor "$base" HEAD &&
     plan="$("$selector" release plan --base "$base" --head HEAD)"; then
    selected="$(jq -ce .images <<< "$plan")"
    echo "Selected $selected since $base."
  else
    echo "Building every image for a manual run or missing baseline."
  fi
  prebuilt='{}'
  if [[ "$selected" != '[]' && "$GITHUB_REF" == refs/heads/main && "$GITHUB_EVENT_NAME" != workflow_dispatch ]]; then
    prebuilt="$(candidate)" || prebuilt='{}'
  fi
fi

map_base=''
if ! jq -e 'index("server")' <<< "$selected" >/dev/null; then
  if [[ -s "$release" ]]; then map_base="$(jq -r '.map_base // empty' "$release")"; fi
elif [[ "${1:-}" == map ]] || { [[ -f "$RUNNER_TEMP/candidate/map-base" ]] && jq -e '.server' <<< "$prebuilt" >/dev/null; }; then
  map_base="$(cat "$RUNNER_TEMP/candidate/map-base")"
  [[ "$map_base" == "$(jq -er '.map_base // .images.server' "$release")" ]]
fi
{
  echo "map_base=$map_base"
  echo "tree=$tree"
  echo "baseline=$images"
  echo "prebuilt=$prebuilt"
  echo "matrix=$selected"
} >> "$GITHUB_OUTPUT"
