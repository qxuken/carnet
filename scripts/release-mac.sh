#!/usr/bin/env bash
# Run the Mac leg independently. GitHub refuses to retry one job while a
# sibling in the same run is building. Never retry signing or test failures.
set -euo pipefail
api="repos/$GITHUB_REPOSITORY/actions"

# The dispatch can return an ID before GET /runs/{id} can see it.
# Retry reads briefly. Retrying a dispatch could start two signing jobs.
read_run() {
  local response delay
  for delay in 2 4 8 16; do
    if response=$(gh api "$api/runs/$1" --jq '[.head_sha, .status, .conclusion] | @tsv'); then
      echo "$response"
      return 0
    fi
    sleep "$delay"
  done
  return 1
}

dispatch() {
  id=$(gh api -H 'X-GitHub-Api-Version: 2026-03-10' "$api/workflows/release.yml/dispatches" \
    -f ref="$GITHUB_REF_NAME" -F 'inputs[mac_only]=true' --jq .workflow_run_id)
  [[ "$id" =~ ^[1-9][0-9]*$ ]]
  echo "Mac build: $GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$id"
}

# Release the dispatch runner immediately. Assembly waits for the Mac only
# if it is still running when the Windows and Linux packages are ready.
if [[ "$1" == start ]]; then
  dispatch
  echo "run_id=$id" >> "$GITHUB_OUTPUT"
  exit 0
fi
[[ "$1" == join && "$2" =~ ^[1-9][0-9]*$ ]]
id=$2
for attempt in 1 2; do
  while true; do
    run=$(read_run "$id")
    read -r sha status result <<<"$run"
    if [[ "$sha" != "$GITHUB_SHA" ]]; then
      echo '::error::The release ref moved. Refusing to mix commits.'
      exit 1
    fi
    [[ "$status" == completed ]] && break
    sleep 30
  done
  if [[ "$result" == success ]]; then
    echo "run_id=$id" >> "$GITHUB_OUTPUT"
    exit 0
  fi

  # User cancellation also yields "cancelled". Require the hosted runner
  # annotation, no assigned runner and no executed steps before a retry.
  [[ "$attempt" == 1 && ( "$result" == failure || "$result" == cancelled ) ]] || break
  job=$(gh api "$api/runs/$id/jobs" --jq '.jobs[] | select(.name=="macos" and .conclusion=="cancelled" and .runner_id==0 and (.steps|length)==0) | .id')
  [[ "$job" =~ ^[1-9][0-9]*$ ]] || break
  annotations=$(gh api "repos/$GITHUB_REPOSITORY/check-runs/$job/annotations")
  jq -e 'any(.[]; .message | contains("job was not acquired by Runner of type hosted"))' <<<"$annotations" >/dev/null || break
  echo '::warning::GitHub could not allocate a Mac. Retrying once.'
  dispatch
done
echo "::error::Mac run $id ended with $result"
exit 1
