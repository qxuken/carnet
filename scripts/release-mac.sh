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

# Full releases join during assembly. A Mac rehearsal joins in the dispatch job.
if [[ "$1" == start ]]; then
  dispatch
  echo "run_id=$id" >> "$GITHUB_OUTPUT"
  exit 0
fi
[[ "$1" == join && "$2" =~ ^[1-9][0-9]*$ ]]
id=$2
# Each missed allocation already spends about 15 minutes in GitHub's queue.
max_attempts=6
for ((attempt=1; attempt<=max_attempts; attempt++)); do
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
  [[ "$result" == failure || "$result" == cancelled ]] || break
  job=$(gh api "$api/runs/$id/jobs" --jq '.jobs[] | select(.name=="macos" and .conclusion=="cancelled" and .runner_id==0 and (.steps|length)==0) | .id')
  [[ "$job" =~ ^[1-9][0-9]*$ ]] || break
  annotations=$(gh api "repos/$GITHUB_REPOSITORY/check-runs/$job/annotations")
  jq -e 'any(.[]; .message | contains("job was not acquired by Runner of type hosted"))' <<<"$annotations" >/dev/null || break
  if (( attempt == max_attempts )); then
    echo "::error::GitHub could not allocate a Mac in $max_attempts attempts. Last run: $id"
    exit 1
  fi
  echo "::warning::GitHub could not allocate a Mac for run $id. Starting attempt $((attempt + 1)) of $max_attempts."
  dispatch
done
echo "::error::Mac run $id ended with $result"
exit 1
