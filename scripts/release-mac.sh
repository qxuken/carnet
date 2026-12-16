#!/usr/bin/env bash
# Run the Mac leg independently. GitHub refuses to retry one job while a
# sibling in the same run is building. Never retry signing or test failures.
set -euo pipefail
api="repos/$GITHUB_REPOSITORY/actions"
for attempt in 1 2; do
  id=$(gh api -H 'X-GitHub-Api-Version: 2026-03-10' "$api/workflows/release.yml/dispatches" \
    -f ref="$GITHUB_REF_NAME" -F 'inputs[mac_only]=true' --jq .workflow_run_id)
  [[ "$id" =~ ^[1-9][0-9]*$ ]]
  echo "Mac attempt $attempt: $GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$id"
  while true; do
    run=$(gh api "$api/runs/$id")
    if [[ $(jq -r .head_sha <<<"$run") != "$GITHUB_SHA" ]]; then
      echo '::error::The release ref moved. Refusing to mix commits.'
      exit 1
    fi
    [[ $(jq -r .status <<<"$run") == completed ]] && break
    sleep 30
  done
  result=$(jq -r .conclusion <<<"$run")
  if [[ "$result" == success ]]; then
    echo "run_id=$id" >> "$GITHUB_OUTPUT"
    exit 0
  fi

  # User cancellation also yields "cancelled". Require the hosted runner
  # annotation, no assigned runner and no executed steps before a retry.
  [[ "$attempt" == 1 && "$result" == cancelled ]] || break
  job=$(gh api "$api/runs/$id/jobs" --jq '.jobs[] | select(.name=="macos" and .conclusion=="cancelled" and .runner_id==0 and (.steps|length)==0) | .id')
  [[ "$job" =~ ^[1-9][0-9]*$ ]] || break
  annotations=$(gh api "repos/$GITHUB_REPOSITORY/check-runs/$job/annotations")
  jq -e 'any(.[]; .message | contains("job was not acquired by Runner of type hosted"))' <<<"$annotations" >/dev/null || break
  echo '::warning::GitHub could not allocate a Mac. Retrying once.'
done
echo "::error::Mac run $id ended with $result"
exit 1
