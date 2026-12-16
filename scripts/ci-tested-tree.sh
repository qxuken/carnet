#!/usr/bin/env bash
# A PR job checks out the temporary merge commit, not the PR head. Compare
# that commit's tree AND parents with the actual merge. Any doubt runs CI.
set -euo pipefail
workflow=$1
shift
parents=$(git show -s --format=%P HEAD)
[[ "$parents" =~ ^[0-9a-f]{40}\ [0-9a-f]{40}$ ]] || exit 0
# Allow main to refresh dependency caches when their inputs change.
if (( $# )) && ! git diff --quiet HEAD^1 HEAD -- "$@"; then exit 0; fi

repo="repos/$GITHUB_REPOSITORY"
head=${parents#* }
url="$repo/actions/workflows/$workflow/runs?event=pull_request&head_sha=$head&per_page=1"
run=$(gh api "$url" --jq '.workflow_runs[0]') || exit 0
# Keep this same-repository, recent and specific to this workflow.
title=$(jq -r --arg repo "$GITHUB_REPOSITORY" '
  select(.conclusion=="success" and .head_repository.full_name==$repo and
         (.created_at | fromdateiso8601) > now-86400) | .display_title' <<<"$run")
[[ "$title" =~ ^PR\ #[0-9]+\ @\ ([0-9a-f]{40})$ ]] || exit 0
tested=$(gh api "$repo/git/commits/${BASH_REMATCH[1]}" --jq '[.tree.sha, .parents[].sha] | join(" ")') || exit 0
[[ "$tested" == "$(git rev-parse HEAD^{tree}) $parents" ]] || exit 0

echo "Same tree and parents as $(jq -r .html_url <<<"$run")" >> "$GITHUB_STEP_SUMMARY"
echo "tested=true" >> "$GITHUB_OUTPUT"
