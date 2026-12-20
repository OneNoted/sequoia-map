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

if [[ "$GITHUB_EVENT_NAME" == pull_request ]]; then
  base="$PR_BASE"
elif [[ "$GITHUB_EVENT_NAME" != workflow_dispatch ]] && previous="$(baseline)"; then
  base="$(jq -er .commit "$RUNNER_TEMP/baseline/release.json")"
  images="$previous"
fi
if [[ -n "${base:-}" ]] && git merge-base --is-ancestor "$base" HEAD &&
   plan="$("$SELECTOR" release plan --base "$base" --head HEAD)"; then
  selected="$(jq -ce .images <<< "$plan")"
  echo "Selected $selected since $base."
else
  echo "Building every image for a manual run or missing baseline."
fi

prebuilt='{}'
if [[ "$selected" != '[]' && "$GITHUB_REF" == refs/heads/main && "$GITHUB_EVENT_NAME" != workflow_dispatch ]]; then
  prebuilt="$(candidate)" || prebuilt='{}'
fi
{
  echo "tree=$tree"
  echo "baseline=$images"
  echo "prebuilt=$prebuilt"
  echo "matrix=$selected"
} >> "$GITHUB_OUTPUT"
